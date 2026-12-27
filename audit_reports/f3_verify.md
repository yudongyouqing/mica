# F3 阶段一审计独立交叉核验报告

- 核验对象: `audit_reports/f3.md`(3 条 Required:F3-01/02/03)
- 仓库: Mica `dev` @ 4076bd6(以当前工作树为准)
- 核验日期: 2026-12-27
- 核验方式: 全程不采信阶段一结论,逐条重读源码与全部调用点;两处 load-bearing 技术断言(Rust 整数 `FromStr` 空白拒绝、swap 对合性)用独立 rustc 程序在临时目录实证复跑;检查了全部相关内嵌测试的锁定情况
- 核验者: 独立上下文交叉核验员(只读,未改任何业务代码)

---

## F3-01｜75｜成立(实锤但需特定配置形态触发)

**结论: 缺陷确认。重复条目/对偶条目在 swap 语义下确实整体互相抵消,全程零报错零日志,无任何冲突检测;不构成误报,也未被任何测试锁定为意图,但触发依赖用户写出重复/对偶配置这一特定形态,按"特定条件可触发"档计 75。**

### 核验证据(全部亲自重读)

1. **根因 1(confirm)** `crates/mica-core/src/config/settings.rs:664-670`:`"key-remap" => match KeyRemap::parse_pair(&value) { Some(r) => settings.key_remap.push(r), ... }` — 逐条 `push`,无去重、无同源位冲突检测。全仓 grep `duplicate|dedup|retain|conflict|重复`(config 目录)仅命中 parse.rs 注释、font-family 注释与 keymap 锚定测试注释,**key-remap 路径零防重逻辑**。对照:`Keymap::bind`(keymap.rs:181-184)对 `keybind` 显式做 `retain` 后值覆盖——同一份配置解析器里 keybind 有重复语义、key-remap 盲推,处理不一致佐证这是遗漏而非设计。
2. **根因 2(confirm + 实证)** `crates/mica-core/src/keymap.rs:42-61`:`apply` 读 `from`/`to` 两布尔位后互换,数学上是 involution。用独立 rustc 程序(临时目录,未触仓库)复刻该函数实证:
   - `ctrl=super` 应用两次 → 位状态 == 原值(identity);
   - 对偶 `ctrl=super` + `super=ctrl`(swap 对两位置对称)→ identity;
   - `ctrl=alt` + `alt=ctrl` → identity;
   - 对照组 `ctrl=super` + `alt=ctrl`(不同源位)不抵消——与发现声称的抵消范围精确一致。
3. **触发输入可写(confirm)** `parse.rs:17-51` 明确保留重复键与出现顺序(测试 `repeated_keys_keep_order` 锁定);`resolve` 无去重;用户配置路径 `%APPDATA%\mica\config`(config/mod.rs:9-14 实读)是纯文本手编文件,复制粘贴残留/多轮追加即产生重复行。
4. **传播链(confirm)** `resolve` Ok → 启动 `window.rs:264`、热重载 `app/config.rs:263`、QT 线程 `quickterm.rs:328` 三处均把 `settings.key_remap` **整表 clone 覆写**进 TLS → 每次按键 `app.rs:932`(kitty 路径)与 `input.rs:231`(`vkey_bytes` 内)调用 `remap_mods`(input.rs:248-251)`fold` 顺序 apply → 双 swap = 恒等 → 发给 pty 的修饰与未配置时完全相同。
5. **零报错零日志(confirm)** 两条均通过 `parse_pair` 校验,`resolve` 返回 Ok;`reload_config` 成功路径仅有字体链 eprintln(app/config.rs:208),无任何 remap 相关告警。
6. **测试锁定情况:** settings.rs 全部 22 个 `#[test]` 与 keymap.rs 测试逐一核对——`key_remap_swaps_mods`(keymap.rs:427-455)只锁定**单条 swap 语义**(注释明言"交换语义(源↔目标)"是有意的),**没有任何测试覆盖重复/对偶条目**,缺陷未被锁定为意图;BOM/清空测试(settings.rs:1066-1067)只测空值 clear。修复方向(同 `from` 位报冲突或覆盖)与现有测试不冲突。
7. **文档缺口(confirm)** "可多条"出现在 settings.rs:141(key-remap 字段注释);keymap.rs:6-9 只定义单条语义。重复语义在全部文档/注释中均未定义,阶段一引用行号有 1 处小偏差(settings.rs:141 才是"可多条"出处),实质成立。

### 与阶段一描述的差异

无实质差异。消费点描述(动作判定看原始修饰、remap 只影响 encode)与 app.rs:867-878(keymap lookup 用 raw mods)、app.rs:932(input.rs:231 用 remapped mods)的实际分工一致。

---

## F3-02｜75｜成立(技术链实锤;触发形态偏离文档示例但属直觉手编)

**结论: 缺陷确认。`palette` 值内部 token 确实不 trim,带空格写法确实判值错误,且单键错误确实在启动时放大为整份用户配置回退出厂默认;未测试锁定空格行为。触发需用户写出内带空格的具体形态,计 75。**

### 核验证据(全部亲自重读 + 实证)

1. **根因(confirm)** `crates/mica-core/src/config/palette.rs:46-57`:`value.split_once('=')` 后 `idx.parse()`(无 trim)与 `parse_hex(hex)`(无 trim)逐字核实;行级 trim 仅在 parse.rs:48(`v.trim().to_string()`),值内空格原样保留。settings.rs:704-708 直传 `&value`,中间无任何二次 trim。
2. **Rust 语义实证:** 独立 rustc 程序复跑:`"0 ".parse::<usize>()` → `Err(invalid digit found in string)`;`" #ff5555".strip_prefix('#')` → None(parse_hex 直接报错;尾空格 `"#ff5555 "` 则 hex.len()==7 ≠ 6 同样报错,palette.rs:99-104)。带空格的两个位置任一命中即 `Err(String)`。
3. **放大链(confirm)** `err.values.push`(settings.rs:705)→ `resolve` 返回 `Err`(settings.rs:370-374)→ 启动路径 `load_settings`(app/config.rs:57-80)在 `Err` 分支 `warn_box` 后 **`Settings::default()`**——全部个性化(键位表/主题/字体链/scrollback/command/strip 全量)替换为出厂默认,实读核实无局部降级;热重载路径(app/config.rs:191-197)保旧 + 弹窗。错误哲学注释(settings.rs:3-4)与实现一致。
4. **触发形态评估(部分修正阶段一措辞)**: 官方权威示例 `crates/mica-core/config/defaults:29-44` 全部是**无内空格**形态 `palette = 0=#1d1f21`;630 个主题文件(parse.rs 金样本测试 + theme.rs:177-198)同样无内空格;README 无 palette 示例。即 `palette = 0 = #ff5555` **不是文档示范形态**,是用户的直觉偏离(行格式 `KEY = VALUE` 用 ` = `,惯性带到值内)。阶段一"与行内其他键写法一致"的说法偏乐观,但"palette 是最常手编的键、空格是高频手编习惯"的定性仍成立。
5. **测试锁定情况:** palette.rs `bad_values_are_errors`(217-225)与 `palette_pair_fills_slot`(163-175)只锁非法值形态(越界/缺 #/3 位/非 palette),**没有任何测试断言带空格形态必须失败或必须成功**——补 trim 修复不与任何金样本测试冲突。630 主题不受影响(阶段一判断正确)。

### 与阶段一描述的差异

触发形态与官方示例的偏离程度被低估(示例全为无空格形态);其余链路描述与源码逐点吻合。

---

## F3-03｜50｜行为属实但属测试锁定的有意设计 + 设计辩论项,不足以定性为缺陷

**结论: 行为描述完全属实(未选中分支缺失主题名确实致命、整份配置确实在启动时弃用),但该行为被 settings.rs:1173-1181 测试显式锁定为意图,且"提前校验"本身有正当性(外观切换路径实测存在,坏分支迟早被消费);阶段一的一条加重论据(is_light 命名预期)经核实为误引。按"设计对齐/卫生项"档计 50。**

### 核验证据

1. **行为属实(confirm)** `crates/mica-core/src/config/settings.rs:344-353`:`select_theme` 选中分支后,`other` 分支经 `theme::find_theme` 校验,失败即 `err.values.push` → `Err`(370-374);`find_theme`(theme.rs:32-66)按归一化名精确扫描 630 文件,miss 即 Err。`resolve` Err → 启动整份回退默认(app/config.rs:75-78)/热重载保旧,放大链与 F3-02 同源,核实无误。
2. **测试锁定(confirm,改变定性)** settings.rs:1173-1181 对 `light:MissingTheme` 显式 `assert!(resolve(...).is_err())`,与其他四种非法配对形态(缺 light、重复 dark、空名、未知 mode)并列锁定——**这是经测试固化的既定意图**,不是疏漏。阶段一自己也承认这一点。任务方"测试锁定是否改变缺陷定性"的要求在此命中:定性应从"缺陷"降为"设计取舍异议"。
3. **"校验强度 ↔ 使用"不对齐论据被削弱(confirm 弱化)** 未选中分支并非"本会话永远不用":`WM_SETTINGCHANGE | WM_THEMECHANGED`(app.rs:2282-2286)→ `system_theme_changed`(app/config.rs:33-41)→ `reload_config` 闭环实读核实,外观切换时该分支即被消费。即配置**客观上是坏的**,迟校验只是把报错推迟到切换时刻(届时同样 Err + 保旧 + 弹窗)。启动时提前报错让用户立刻知道配置有拼写错误,是有可辩护性的 fail-fast;其代价(整份回退)是本项目对所有值错误统一适用的错误哲学(settings.rs:3-4),并非该分支独有。
4. **阶段一加重论据之一证伪(refuted)** 阶段一称"is_light 判定(theme.rs:117-129)与用户命名预期可能有出入,误配概率不低"。核实:`is_light` 仅用于 `list_themes` 的 UI 摘要(theme.rs:117-129),**`select_theme`(settings.rs:377-411)从不调用它**——dark/light 分支选择完全由用户写的 `dark:`/`light:` 字面标签决定,主题名缺失与否只取决于名字是否存在于库内,与 is_light 启发式无关。该加重情节不成立。
5. **消费点(confirm)** `settings.theme_name = selected_theme`(settings.rs:366)、主题片段仅对选中名应用(355-364),未选中分支确实只校验不消费——阶段一这部分描述准确。

### 定性

真实行为 + 真实可达,但:(a) 测试锁定为意图;(b) fail-fast 有正当性且坏配置迟早被消费;(c) 失效半径是全局哲学非本分支特有;(d) 一条加重论据误引。综合属"设计对齐/卫生项"而非可达缺陷 → 50。若未来要改,降级为 warning 通道的方向可行(外观切换闭环已在,迟校验天然可达,阶段一修复方向核实无技术障碍)。

---

## 汇总表

| ID | 阶段一定级 | 核验得分 | 核验结论 | 一句话 |
|---|---|---|---|---|
| F3-01 | Required | **75** | 成立 | swap 抵消经独立程序实证,重复/对偶条目静默失效、零检测零日志、无测试锁定;需特定配置形态触发 |
| F3-02 | Required | **75** | 成立 | 空格形态判错 + 启动整份回退默认全链实锤(Rust FromStr 拒空白实证);官方示例全为无空格形态,触发依赖用户直觉偏离 |
| F3-03 | Required | **50** | 属实但降级为设计项 | 行为属实但被测试锁定为意图,fail-fast 有正当性(外观切换迟早消费),"is_light 命名误配"论据经核实为误引 |

统计: 3 条全部核验;>=75 分 2 条(F3-01、F3-02);降级 1 条(F3-03);误报 0 条。

## 核验方法附注

- 实证程序: 临时目录独立 rustc 编译运行(未触仓库任何文件),复刻 keymap.rs:42-61 的 `apply` 与 Rust std `parse`/`strip_prefix` 语义;输出确认 swap involution(identity ×3 组)与 `"0 ".parse::<usize>() = Err`。
- 测试锁定排查: settings.rs 22 个 `#[test]`、palette.rs 9 个、parse.rs 13 个、keymap.rs 8 个、theme.rs 6 个逐一核对;无任何测试覆盖 key-remap 重复条目与 palette 值内空格;F3-03 行为被 settings.rs:1173-1181 正向锁定。
- 全部引用行号以当前工作树实读为准;阶段一行号引用除 F3-01"可多条"出处(实为 settings.rs:141 非 keymap.rs:6-9)与 F3-03 is_light 误引外均核实无误。
