# F7 阶段一发现 独立交叉核验报告

- 核验对象:`audit_reports/f7.md`(4 条 Required)。
- 核验基线:分支 `dev` @ 4076bd6 **工作树**(frame.rs 含未提交本地修改,已逐段核对 diff:220 insertions/97 deletions 主体为 `optical_cap_text_y` 光学居中重构与 `route('H')` 锚定,涉及 frame.rs:3262-3276 及 build_pane_header/加号/溢出箭头锚点调整与测试 mock;**不触及** UV/图集契约与下述任一发现路径,阶段一"该重构未破坏契约"的判断成立)。
- 核验方法:逐条回读源码(wgpu 30.0.2 / wgpu-core 30.0.1 registry 源码全文比对),把每条当"待证伪假设"独立追链,不采信阶段一结论。

---

## F7-01｜75｜属实(机制端到端实锤;触发需进程 GPU 图集预算承压,特定条件可达;且核验发现比阶段一更严重的"永久不愈"细节)

### 核验证据(全部亲自回读)

1. **配额拒绝无淘汰兜底——属实。** `pipeline.rs:689`(共享池):
   ```rust
   if let Some(cp) = valid.then(|| self.budget.reserve(color_bytes)).flatten() { ... }
   ```
   单次 `reserve`,失败即整块跳过。对比单色平面 `pipeline.rs:547-565`:`evict_lru` 循环 + poll 重试 + 退役旧条目三段兜底。独立 Renderer 路径 `pipeline.rs:1701` 同构(`reserve_atlas` 双配额一次尝试,无循环;对比单色 1550-1571 有三段兜底)。旧小尺寸 `entry.textures.color` / `resource.color_texture` 原样保留,未淘汰、未退役、未置 degraded。
2. **脏矩形向过期小纹理越界上传——属实。** `alloc_color_rect`(atlas.rs:856-932)按 256 行页追加,新页中字形经 `color_changed(rect)`(atlas.rs:946)记录**真实 w/h 且 v ≥ 旧高度**的矩形;`color_dirty_rects_since` → `collect_dirty_rects`(atlas.rs:480-544)如实产出这些矩形(日志过期时回退全幅 rect,同样越界)。`upload_plane_rect_raw`(pipeline.rs:896-947)对 rect 与纹理尺寸**无任何钳制/断言**,直接以 `(rect.u, rect.v)` 为 origin、`Extent3d{rect.w, rect.h}` 调 `write_texture` → extent 超出旧纹理高度,wgpu 校验拒绝(CopyError)。
3. **错误被吞、上传丢失——属实。** app 侧 uncaptured error 处理器仅 `eprintln!("[wgpu] uncaptured error: {e}")`(mica-app/src/app/render.rs:111-113),设备不死,上传静默丢弃。
4. **无条件提交 revision——属实。** 共享路径 `pipeline.rs:785`、独立路径 `pipeline.rs:1778`:`entry.color_revision = atlas.color_revision()` 在上传循环后**无条件**执行。此后渲染器 `bound_atlas_key`(含 CPU 图集 color_rev/cw/ch,pipeline.rs:1894)与池内 entry 的虚假 revision 一致,`set_atlas` 热路径(pipeline.rs:1496-1508)直接短路——**不再重试,静默固化**。
5. **错绘链路——属实。** `draw_batch_with_offset_and_opacity` 的 globals `pane_offset_color_atlas.zw` 取自 `self.atlas_color_texture` 的实际宽高(pipeline.rs:2182-2191、2203)= 旧小纹理;而字形 UV 是 CPU 图集新坐标(shader 内除以 globals 尺寸),新页字形 UV.y > 1;`glyph_sampler` 地址模式为 `SamplerDescriptor::default()` = ClampToEdge(pipeline.rs:312-317)→ 采到边缘纹素垃圾。
6. **触发可达性(核验修正/补充):** 预算为进程 OnceLock 128 MiB(atlas.rs:136-141、59);生产图集 `GlyphAtlas::try_new(512, 512)`(font/dwrite.rs:373),单色上限 512×8192=4 MiB/pane、彩色平面与单色共享 16 MiB CPU 上限(PANE_ATLAS_BYTES,atlas.rs:58)。多窗多 pane + emoji 混排可将 128 MiB 消耗至临界——**特定条件可达,非默认必现,75 分**。
7. **⚠ 核验新增加重细节(阶段一未发现):** 所谓"自愈"不完整。配额释放后重建成功时走拷贝路径(pipeline.rs:704-716):旧纹理内容拷入新大纹理后 `crev = entry.color_revision`——即被虚假提交的 revision。**被阻塞期间插入的新页字形纹素(其脏矩形已被虚假提交消费)永远不会再上传**,错绘持续到图集 generation 重建(prepare_frame/字体重载/图集死亡)为止。阶段一"直至配额释放才自愈"低估了损伤时长。

### 结论

机制全部属实、代码证据链完整;触发需预算承压(多窗+emoji),定 75。修复方向(阶段一所列 a/b + 上传前 `rect.v+rect.h <= texture.height()` 校验)成立,建议补第 3 条:虚假提交的 revision 需要回滚或重建成功时强制全幅上传。

---

## F7-02｜85｜属实(代码路径无条件实锤:每窗一份 + 窗口线程同步解码;极端 VRAM 数字为特定规模,冻结卡顿对开启该功能的用户必现)

### 核验证据

1. **无预算、无共享——属实。** `set_background_image`(pipeline.rs:1979-2035):`crate::background::load(p)?` 同步解码 → `device.create_texture` 直建,全程无 `ByteBudget/BytePermit` 记账;`bg_texture` 是 **Renderer 实例字段**(pipeline.rs:1033),`SharedGpu/SharedAtlasPool` 完全不感知,跨窗零去重。每个窗口的 Renderer 各建一份 ≤4096²×4 = 64 MiB 纹理。
2. **同步解码跑在窗口线程——属实。** 调用点四处,全部窗口线程:
   - 启动/副窗 bootstrap:window.rs:665-672;
   - 设置热重载 `reload_config`:config.rs:304-308(每次改设置逐窗各解码一份);
   - device-lost 重建:render.rs:181-183(在 `rebuild_gpu_after_loss` 内,即 draw_frame 帧驱动中);
   - 入口函数本体:window.rs:247-253。
   无后台解码线程、无解码产物进程级缓存(同一张图 N 窗 = N 次完整解码)。
3. **解码+Lanczos3 预算——属实。** background.rs:16-21(encoded 64 MiB / pixels 64M / decoded 256 MiB / side 32768),`:64-71` 长边钳 4096 后 `imageops::resize(Lanczos3)`。8192² 源图恰好卡 64M px 上界:解码 ≤256 MiB + 重采样再 +64 MiB,全程持窗口消息循环线程。数百 ms 至秒级阻塞成立。
4. **OOM→设备丢失→全窗重建链——属实。** `SharedGpu::new` 全进程单 Device;`create_texture` OOM 走 hal `DeviceError::OutOfMemory` → wgpu-core `Device::handle_hal_error` → `lose()`(wgpu-core resource.rs:701-710);app 的 device-lost 回调递增 `GPU_LOST_EPOCH`(render.rs:107-110),各窗 draw_frame 检测纪元后逐窗重建(render.rs:263-272)。10 窗 × 64 MiB ≈ 640 MiB 的线性翻倍数字成立。

### 结论

机制无条件实锤:凡启用背景图,每窗一份纹理 + 每次开窗/重载设置同步解码必然发生(卡顿必现);640 MiB/OOM 属规模特定。定 85。修复方向(SharedGpu 按 (路径,mtime) 共享 + 解码移出窗口线程)成立。

---

## F7-03｜75｜属实(帧内同步 PNG 解码实锤;逐帧停顿需 revision 连续刷新的 PNG 图流,单张静态 PNG 仅一次性停顿)

### 核验证据

1. **解码内联在 draw 调用——属实。** pipeline.rs:2300-2319:`ImagePayload::Png` 分支在 `draw_stored_image` 内联 `image::ImageReader::decode()` + `to_rgba8()`,limits `max_alloc = MAX_GPU_IMAGE_BYTES(64 MiB)`(pipeline.rs:2305-2308),解码后 `to_rgba8()` 再复制一份(Cow::Owned),随后同步 `queue.write_texture`(2349-2368)。无 staging 复用、无每帧解码预算/节流。
2. **调用点确在帧内——属实。** mica-app/src/app/render.rs:1044 `begin_frame` → 1085-1091 `draw_stored_image`(每个可见 placement)→ 1113 `end_frame`(flush + submit + present)。解码时长直接推迟 present。
3. **缓存与 revision 契约——属实。** 缓存键 `(pane_id, stored.id)`,revision 相等才命中(pipeline.rs:2285-2288);mica-core 侧 `f=100` PNG 原样存 `ImagePayload::Png`(protocol/graphics.rs:1495-1501),同 id 重传 `revision: self.tick` 单调递增(graphics.rs:1526、2642-2668 测试锁明"overwrite 同 id 必 bump revision")→ kitty 动画式连续重传 = 逐帧全额解码,5 ms 合帧窗与 MAX_FRAME_WAIT 节拍失效。
4. **限定条件:** 静态图仅首帧解码一次(缓存命中后零开销);Rgba8 直传 payload(`f=32`)不走此分支;逐帧停顿需要 PNG 载荷 + revision 连续刷新的图流(kitty `f=100` 动画/Sixel 动图上游持续重传)。属"特定条件可触发,75"。最坏单次代价:64 MiB 解码分配 + ≤64 MiB RGBA 副本,量级判断成立。

### 结论

机制属实、调用时序核实;触发依赖 PNG 载荷图流的 revision churn。定 75。修复方向(解码移帧外/每帧解码预算节流)成立且成本低。

---

## F7-04｜75｜部分属实(租约不归还 + 预算棘轮成立,但 wgpu 回调语义需修正:闭包并非"永不触发",而是在核心 Queue 被销毁时补发;Mica 恰好在常见路径上用 mem::forget 永久阻止该销毁,使棘轮在特定组合下成立)

### 核验证据

1. **租约在闭包内归还——属实。** `SharedAtlasPool::retire_entry`(pipeline.rs:473-485):`queue.submit([])` + `on_submitted_work_done` 闭包内才 `destroy()` 并 drop `_process_permit/_color_process_permit`;`Renderer::retire_atlas`(1442-1454,双租约)、fallback + retirement slot(1412-1431)同机制。
2. **预算复用——属实。** `gpu_atlas_budget()` OnceLock 进程单例(atlas.rs:136-141,128 MiB);`SharedGpu::new` 默认取它(pipeline.rs:823-825);app 重建路径 `init_window_gpu_with_size` → `SharedGpu::new`(render.rs:114)复用同一实例——丢失前欠的账,重建后照扣。
3. **wgpu-core 30.0.1 语义(核验修正阶段一表述):**
   - `Device::lose`(resource.rs:5415-5434)只调用 `device_lost_closure`,不补发 submission closures——**属实**;
   - 但阶段一"尚未完成的提交的闭包永不触发"的表述**不准确**。逐段核验 wgpu-core 源码:
     a. `allocate_submission`(queue.rs:1596-1618)先占 `active_submission_index` 再 `check_is_valid`;`submit_pending_submission` 仅在 **raw submit 成功后**才 `last_successful_submission_index.fetch_max(index)`(queue.rs:1724-1729)并 `track_submission`(1732)——即**所有被跟踪的 active submission 必然 ≤ last_successful_submission_index**;
     b. `Queue::drop`(queue.rs:275-317)以 `maintain(last_successful_submission_index)` 补发,而 `triage_submissions`(life.rs:328-357)按 `partition_point(index <= last_done)` 全量排空 active 并无条件 drain 独立 `work_done_closures` 列表——**核心 Queue 销毁时,全部未触发闭包(含丢失时在途的)都会补发**;
     c. wgpu-core `Device` 仅持 `Weak<Queue>`(resource.rs:212、get_queue:770-772),泵线程 `PendingRetirement` 持有的 `wgpu::Device`(只包 `context` Arc + id)不会钉住核心 Queue——泵对死设备 poll 确实无法补发卡住的闭包(阶段一这点属实:DX12 丢失后 fence 停在旧值,`Device::maintain` 的 triage 只补发 ≤ fence 值的闭包,resource.rs:899-915)。
4. **Mica 侧使补发永不发生——属实且比阶段一所述更普遍。** 核心 Queue 的销毁仅由 `CoreQueue::drop → Global::queue_drop(id)`(wgpu-30.0.2 backend/wgpu_core.rs:2166-2170)驱动;`wgpu::Queue` 包装(CoreQueue 只存 context+id,**无强 Arc**)意味着每个被 forget 的 `wgpu::Queue` 克隆都永久阻止 `queue_drop`。Mica 恰恰在两处 deliberate forget:
   - **副窗关闭**:`message_loop` 退出序 `release_atlas_resources()` 后 `std::mem::forget(gpu)`(window.rs:1167-1182),注释明言"repeated secondary-window open/close cycles"为常态路径;被 forget 的 WindowGpu→Renderer 持 `device/queue` 克隆(pipeline.rs:987-988、1288-1289)。
   - **QuickTerm 关闭**:`renderer.release_atlas_resources(); std::mem::forget(renderer); ...`(quickterm.rs:507-510)。
   主窗退出路径同为 forget(window.rs:1182)但彼时进程将终止,无影响。
5. **棘轮成立的完整条件(核验修正):** GPU 丢失时存在**在途未完成**的退役租约闭包(丢失瞬间 fence 未达该提交序号)+ 旧核心 Queue **永不被销毁**(存在任一 forget 残留的 queue 克隆,即进程曾关闭过副窗或 QT——常见会话即满足)。此时该租约永久占住 `gpu_atlas_budget()`(单色 ≤4 MiB + 彩色 ≤~12 MiB/条),新 SharedGpu 复用同一预算 → 棘轮缩水。反之,若进程从未 forget 过 queue 克隆(纯单主窗会话),所有窗口重建后旧 SharedGpu/Queue 正常 drop、闭包在 Queue::drop 全量补发、租约归还——**不发生棘轮**。阶段一"每次 GPU 重置必缩水"的断言过强,修正为上述条件组合。
6. **⚠ 核验新增放大器(阶段一未发现):** 退役泵的 `done` 标志(pipeline.rs:1420-1431)同样依赖 `on_submitted_work_done`;设备丢失时在途的 `done` 永不置位 → `PendingRetirement`(持 32 槽预算 `retirement_slots` 的 1 个 permit,`_slot`)被泵永久 retain(pipeline.rs:1099-1102)。丢失后每关一窗泄漏 1 槽,32 次后 `Renderer::from_parts` 的 `slots.reserve(1)`(pipeline.rs:1220-1223)永久失败 → **新窗/QT 创建直接报 "active/retiring GPU context limit reached"**,比预算缩水更早到达不可用。

### 结论

"租约只在闭包归还 + 预算进程级复用 + 设备丢失后闭包补发受阻"三点均经源码证实;但阶段一对 wgpu 语义的表述需修正(补发发生在核心 Queue drop 时,由 `last_successful_submission_index` 全量覆盖被跟踪提交),棘轮真实触发需要"在途租约 × forget 残留的 queue 克隆"组合,属特定条件可触发,定 75。修复方向(双路径归还:destroy 完成或 device-lost 信号核销;或由 sweep_dead 在 poll 确认后归还)成立;建议同时把泵 `done` 改为"poll 返回错误/设备失效即核销 slot"。

---

## 汇总表

| ID | 阶段一定级 | 核验得分 | 核验结论 | 关键证据位置 |
|---|---|---|---|---|
| F7-01 | Required | **75** | 属实:彩色平面扩容 reserve 无淘汰兜底、越界上传、无条件提交 revision,emoji 静默错绘;加重:被阻塞期纹素在"自愈"后仍永久缺失(拷贝路径复用虚假 revision) | pipeline.rs:689/762-786/896-947、1701/1761-1778;atlas.rs:856-932/480-544;app render.rs:111-113 |
| F7-02 | Required | **85** | 属实:背景纹理无预算无共享、每窗一份,解码+Lanczos3 同步阻塞窗口线程(开窗/重载设置/设备重建三路径均必现);VRAM 线性翻倍与 OOM 为规模特定 | pipeline.rs:1979-2035、1033;background.rs:16-75;window.rs:247-253/665-672;config.rs:304-308;app render.rs:181-183 |
| F7-03 | Required | **75** | 属实:PNG 解码内联帧内(begin/end_frame 之间),present 被解码时长推迟;逐帧停顿需 revision 连续刷新的 PNG 图流 | pipeline.rs:2300-2368;app render.rs:1044/1085-1091/1113;graphics.rs:1495/1526 |
| F7-04 | Required | **75** | 部分属实:租约闭包归还 + 预算 OnceLock 复用 + 泵无法补发均实锤;但 wgpu 在核心 Queue drop 时会全量补发闭包,棘轮需"在途租约 × forget 残留 queue 克隆(副窗/QT 关闭即产生)"组合;另核验新增 32 槽退役配额泄漏放大器(丢失后关窗 32 次 → 新窗创建永久失败) | pipeline.rs:473-485/1087-1111/1412-1454;atlas.rs:136-141;window.rs:1167-1182;quickterm.rs:507-510;wgpu-core-30.0.1 queue.rs:275-317/1596-1732、life.rs:328-357、resource.rs:5415-5434/212;wgpu-30.0.2 wgpu_core.rs:2166-2170 |

统计:核验 4 条;属实/部分属实 4 条;误报 0 条;得分 ≥75 共 **4** 条(F7-01=75、F7-02=85、F7-03=75、F7-04=75)。

### 对阶段一报告的修正清单

1. F7-04 的 wgpu 语义表述:闭包并非"永不触发",核心 Queue drop 时经 `triage_submissions(last_successful_submission_index)` 全量补发;所有被跟踪提交必然 ≤ last_successful(提交成功是 track_submission 的前置),故补发覆盖完整。真实泄漏条件是 Mica 的 deliberate forget 阻止了 queue_drop。
2. F7-04 补充放大器:丢失后在途的 pump `done` 永不置位 → 32 槽退役配额按次泄漏 → 最终新窗创建硬失败。
3. F7-01 补充加重:虚假 revision 经拷贝路径(pipeline.rs:704-716 `crev = entry.color_revision`)带入重建成功后的新纹理,被阻塞期插入的纹素永不补传,"配额释放即自愈"不成立(仅状态机自愈,内容不自愈)。
4. frame.rs 工作树 diff(光学居中重构)经逐段核对,不触及本四条任一路径,阶段一"不破坏契约"判断维持。
