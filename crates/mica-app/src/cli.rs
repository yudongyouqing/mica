//! Command parsing is pure: invalid input never connects to or starts an instance.
use mica_core::ipc::{BadgeState, IpcRequest, SplitDirection};

#[derive(Debug)]
pub(crate) enum Command {
    Control {
        request: Box<IpcRequest>,
        json: bool,
    },
    Watch {
        pane_id: Option<u64>,
        events: Option<String>,
    },
    /// Phase A:`mica +check-update [--json]`(本地执行,不走 IPC)。
    CheckUpdate { json: bool },
    /// Phase A:`mica +update [--yes]`(下载→校验→安装蹦床)。
    Update { yes: bool },
}

pub(crate) fn parse(args: &[String], id: u64) -> Result<Command, String> {
    let command = args.first().ok_or("缺少命令")?.as_str();
    // 本地自更新命令(Phase A):不建 IPC 请求,只解析各自旗标
    match command {
        "+check-update" => {
            let mut json = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--json" => json = true,
                    other => return Err(format!("+check-update: 不支持参数 {other}")),
                }
            }
            return Ok(Command::CheckUpdate { json });
        }
        "+update" => {
            let mut yes = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--yes" => yes = true,
                    other => return Err(format!("+update: 不支持参数 {other}")),
                }
            }
            return Ok(Command::Update { yes });
        }
        _ => {}
    }
    // 启动类选项(--cwd/--command/--env):split 复用同一条 pane 创建管线
    let launch = matches!(command, "new-tab" | "new-window" | "split");
    // profile 位与字号只属于整标签/整窗启动;split 不收
    let profiled = matches!(command, "new-tab" | "new-window");
    let targetable = matches!(command, "send" | "focus" | "read" | "badge");
    let op = match command {
        "new-tab" | "new-window" | "split" | "list" | "focus" | "zoom" | "resize-pane"
        | "swap-pane" | "break-pane" => command,
        "send" => "send-text",
        "read" => "read-text",
        "badge" => "set-badge",
        "close" => "close-pane",
        "title" => "set-title",
        "watch" => "watch",
        _ => return Err(format!("未知命令: {command}")),
    };
    let mut request = IpcRequest::new(id, op);
    let mut json = false;
    let mut literal = false;
    let mut words = Vec::new();
    let mut events = None;
    let mut target_set = false;
    let mut options = true;
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        if options && arg == "--" {
            options = false;
            i += 1;
            continue;
        }
        if options && arg.starts_with('-') {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            // Text is variadic. Preserve command arguments such as
            // `codex --resume --json`; only target/legacy send switches retain
            // their old anywhere-in-the-argument-list interpretation.
            if command == "send"
                && !words.is_empty()
                && !matches!(flag, "--pane" | "--tab" | "--qt" | "--literal")
            {
                words.push(arg.as_str());
                i += 1;
                continue;
            }
            let takes_value = matches!(
                flag,
                "--pane"
                    | "--tab"
                    | "--cwd"
                    | "--command"
                    | "--env"
                    | "--font-size"
                    | "-f"
                    | "--lines"
                    | "--state"
                    | "--text"
                    | "--events"
                    | "--target"
                    | "--direction"
                    | "--set"
                    | "--delta"
                    | "--with"
                    | "--window"
            );
            let value = if takes_value {
                Some(match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        args.get(i)
                            .ok_or_else(|| format!("{flag} 缺少参数"))?
                            .as_str()
                    }
                })
            } else {
                if inline.is_some() {
                    return Err(format!("{flag} 不接受参数"));
                }
                None
            };
            match flag {
                "--json" if command != "watch" => json = true,
                "--literal" if command == "send" => literal = true,
                "--pane"
                    if targetable
                        || matches!(
                            command,
                            "watch"
                                | "close"
                                | "title"
                                | "zoom"
                                | "resize-pane"
                                | "swap-pane"
                                | "break-pane"
                        ) =>
                {
                    if target_set {
                        return Err("只能指定一个目标".into());
                    }
                    request.pane_id =
                        Some(value.unwrap().parse().map_err(|_| "--pane 应为非负整数")?);
                    target_set = true;
                }
                "--tab" if targetable || command == "close" => {
                    if target_set {
                        return Err("只能指定一个目标".into());
                    }
                    let tab: i64 = value
                        .unwrap()
                        .parse()
                        .map_err(|_| "--tab 应为从 0 起的标签序号")?;
                    if tab < 0 {
                        return Err("--tab 应为从 0 起的标签序号; Quick Terminal 使用 --qt".into());
                    }
                    request.tab = Some(tab);
                    target_set = true;
                }
                "--qt" if targetable => {
                    if target_set {
                        return Err("只能指定一个目标".into());
                    }
                    request.tab = Some(-1);
                    target_set = true;
                }
                // Phase B 多窗 IPC 寻址:--window <id> 定向到指定窗口
                // (id 与 `mica list` 的 WINDOW 列同源);focus 下亦算一种
                // 目标——与 --pane/--tab/--qt 同锁互斥(F12-09:此前只置位
                // 不检查,`focus --pane=5 --window=9` 被静默合并成双目标)
                "--window" if matches!(command, "new-tab" | "focus" | "list") => {
                    let id: u64 = value
                        .unwrap()
                        .parse()
                        .map_err(|_| "--window 应为非负整数(mica list 的 WINDOW 列)")?;
                    if command == "focus" {
                        if target_set {
                            return Err("只能指定一个目标".into());
                        }
                        request.window_id = Some(id);
                        target_set = true;
                    } else {
                        request.window_id = Some(id);
                    }
                }
                "--cwd" if launch => request.cwd = Some(value.unwrap().into()),
                "--command" if launch => request.command = Some(value.unwrap().into()),
                "--env" if launch => {
                    let (key, val) = value
                        .unwrap()
                        .split_once('=')
                        .ok_or("--env 应为 KEY=VALUE")?;
                    if key.is_empty() || key.contains('\0') || val.contains('\0') {
                        return Err("--env 的名称不能为空,名称和值不能包含 NUL".into());
                    }
                    if key.eq_ignore_ascii_case("MICA_PANE_ID") {
                        return Err("MICA_PANE_ID 由 Mica 分配,不能覆盖".into());
                    }
                    request
                        .env
                        .get_or_insert_with(Default::default)
                        .insert(key.into(), val.into());
                }
                "--target" if command == "split" => {
                    if target_set {
                        return Err("只能指定一个目标".into());
                    }
                    request.pane_id = Some(
                        value
                            .unwrap()
                            .parse()
                            .map_err(|_| "--target 应为非负整数")?,
                    );
                    target_set = true;
                }
                "--direction" if command == "split" => {
                    request.direction = Some(
                        SplitDirection::from_cli_label(value.unwrap())
                            .ok_or("--direction 应为 right|down|horizontal|vertical")?,
                    );
                }
                "--direction" if command == "resize-pane" => {
                    request.resize_dir = Some(
                        mica_core::layout::ResizeDir::from_cli_label(value.unwrap())
                            .ok_or("--direction 应为 left|right|up|down")?,
                    );
                }
                "--delta" if command == "resize-pane" => {
                    let d: f32 = value.unwrap().parse().map_err(|_| "--delta 应为数字")?;
                    if !d.is_finite() || !(0.01..=0.5).contains(&d) {
                        return Err("--delta 应在 0.01..=0.5 范围内".into());
                    }
                    request.delta = Some(d);
                }
                "--equalize" if command == "resize-pane" => {
                    request.equalize = Some(true);
                }
                "--on" if command == "zoom" => {
                    if request.zoom.is_some() {
                        return Err("--on 与 --off 只能二选一".into());
                    }
                    request.zoom = Some(true);
                }
                "--off" if command == "zoom" => {
                    if request.zoom.is_some() {
                        return Err("--on 与 --off 只能二选一".into());
                    }
                    request.zoom = Some(false);
                }
                "--with" if command == "swap-pane" => {
                    request.target_pane_id =
                        Some(value.unwrap().parse().map_err(|_| "--with 应为非负整数")?);
                }
                "--set" if command == "title" => {
                    if request.title.is_some() || request.title_clear.is_some() {
                        return Err("--set 与 --clear 只能二选一".into());
                    }
                    let text = value.unwrap().trim();
                    if text.is_empty() {
                        return Err("--set 不能为空标题;清除请用 --clear".into());
                    }
                    request.title = Some(text.chars().take(64).collect());
                }
                "--clear" if command == "title" => {
                    if request.title.is_some() || request.title_clear.is_some() {
                        return Err("--set 与 --clear 只能二选一".into());
                    }
                    request.title_clear = Some(true);
                }
                "--font-size" | "-f" if profiled => {
                    let size: f32 = value.unwrap().parse().map_err(|_| "字号应为数字")?;
                    if !size.is_finite() || size <= 0.0 {
                        return Err("字号应为有限正数".into());
                    }
                    request.font_size = Some(size);
                }
                "--lines" if command == "read" => {
                    request.lines =
                        Some(value.unwrap().parse().map_err(|_| "--lines 应为非负整数")?);
                }
                "--scrollback" if command == "read" => request.include_scrollback = Some(true),
                "--state" if command == "badge" => {
                    request.badge_state = Some(match value.unwrap() {
                        "none" => BadgeState::None,
                        "idle" => BadgeState::Idle,
                        "running" => BadgeState::Running,
                        "attention" => BadgeState::Attention,
                        _ => return Err("--state 应为 none|idle|running|attention".into()),
                    })
                }
                "--text" if command == "badge" => request.badge_text = Some(value.unwrap().into()),
                "--sticky" if command == "badge" => request.badge_sticky = Some(true),
                "--events" if command == "watch" => {
                    let filter = value.unwrap();
                    if filter.split(',').any(|v| {
                        !matches!(
                            v,
                            "exit" | "cwd" | "prompt" | "title" | "badge" | "lifecycle"
                        )
                    }) {
                        return Err(
                            "--events 应为 exit,cwd,prompt,title,badge,lifecycle 的逗号分隔子集"
                                .into(),
                        );
                    }
                    events = Some(filter.into());
                }
                _ => return Err(format!("{command}: 不支持参数 {flag}")),
            }
        } else if command == "send" {
            words.push(arg.as_str());
        } else if profiled && request.profile.is_none() {
            request.profile = Some(arg.clone());
        } else {
            return Err(format!("{command}: 多余参数 {arg}"));
        }
        i += 1;
    }
    if command == "send" {
        if words.is_empty() {
            return Err("send 缺少文本".into());
        }
        let joined = words.join(" ");
        request.text = Some(if literal {
            joined
        } else {
            String::from_utf8(mica_core::ipc::unescape_send(&joined)).expect("UTF-8 preserved")
        });
    }
    if command == "focus" && !target_set {
        return Err("focus 需要 --pane=ID、--tab=N 或 --qt".into());
    }
    if command == "close" && !target_set {
        return Err("close 需要 --pane=ID 或 --tab=N(Quick Terminal 不可经控制面关闭)".into());
    }
    if command == "badge" && request.badge_state.is_none() {
        return Err("badge 需要 --state".into());
    }
    if command == "title" && request.title.is_none() && request.title_clear.is_none() {
        return Err("title 需要 --set TEXT 或 --clear".into());
    }
    if command == "resize-pane"
        && request.resize_dir.is_none()
        && !request.equalize.unwrap_or(false)
    {
        return Err("resize-pane 需要 --direction left|right|up|down 或 --equalize".into());
    }
    if command == "watch" {
        return Ok(Command::Watch {
            pane_id: request.pane_id,
            events,
        });
    }
    Ok(Command::Control {
        request: Box::new(request),
        json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn update_commands_parse_flags_and_reject_unknowns() {
        let Command::CheckUpdate { json } = parse(&args(&["+check-update"]), 1).unwrap() else {
            panic!("check-update");
        };
        assert!(!json);
        let Command::CheckUpdate { json } = parse(&args(&["+check-update", "--json"]), 1).unwrap()
        else {
            panic!("check-update --json");
        };
        assert!(json);
        let Command::Update { yes } = parse(&args(&["+update"]), 1).unwrap() else {
            panic!("update");
        };
        assert!(!yes);
        let Command::Update { yes } = parse(&args(&["+update", "--yes"]), 1).unwrap() else {
            panic!("update --yes");
        };
        assert!(yes);
        for invalid in [
            vec!["+check-update", "--yes"],
            vec!["+check-update", "extra"],
            vec!["+check-update", "--json=1"],
            vec!["+update", "--json"],
            vec!["+update", "--yes=1"],
            vec!["+update", "now"],
        ] {
            assert!(parse(&args(&invalid), 1).is_err(), "{invalid:?}");
        }
        // 旧命令不受影响:仍是 Control
        assert!(matches!(
            parse(&args(&["list"]), 1).unwrap(),
            Command::Control { .. }
        ));
    }

    #[test]
    fn launch_options_keep_spaces_equals_and_repeated_env() {
        let Command::Control { request, json } = parse(
            &args(&[
                "new-window",
                "PowerShell",
                "--cwd",
                "C:/a b",
                "--command",
                "pwsh -NoLogo",
                "--env",
                "ONE=1=2",
                "--env",
                "TWO=中文",
                "--font-size",
                "12",
                "--json",
            ]),
            7,
        )
        .unwrap() else {
            panic!("control")
        };
        assert_eq!(request.op, "new-window");
        assert_eq!(request.id, 7);
        assert_eq!(request.profile.as_deref(), Some("PowerShell"));
        assert_eq!(request.cwd.as_deref(), Some("C:/a b"));
        assert_eq!(request.command.as_deref(), Some("pwsh -NoLogo"));
        assert_eq!(request.env.as_ref().unwrap()["ONE"], "1=2");
        assert_eq!(request.env.as_ref().unwrap()["TWO"], "中文");
        assert_eq!(request.font_size, Some(12.0));
        assert!(json);
    }

    #[test]
    fn invalid_options_are_not_treated_as_profiles_or_text() {
        for invalid in [
            vec!["new-tab", "--cwd"],
            vec!["new-tab", "--font-size", "NaN"],
            vec!["send", "--pane=x", "hello"],
            vec!["focus"],
            vec!["focus", "--pane=3", "--tab=1"],
            vec!["read", "--tab=-1"],
            vec!["read", "--lines", "-2"],
            vec!["new-tab", "--env", "=oops"],
            vec!["badge", "--state", "oops"],
            vec!["watch", "--events", "bad"],
            vec!["list", "--cwd", "x"],
            vec!["send", "--typo", "hello"],
            vec!["split", "--direction", "sideways"],
            vec!["split", "--target=x"],
            vec!["split", "--target=1", "--target=2"],
            vec!["split", "PowerShell"],
            vec!["split", "--font-size", "12"],
            vec!["close"],
            vec!["close", "--pane=x"],
            vec!["close", "--pane=1", "--tab=0"],
            vec!["close", "--qt"],
            vec!["title"],
            vec!["title", "--set", ""],
            vec!["title", "--set", "a", "--clear"],
            vec!["title", "--qt"],
        ] {
            assert!(parse(&args(&invalid), 1).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn split_options_target_direction_and_launch_env() {
        let Command::Control { request, json } = parse(
            &args(&[
                "split",
                "--target=7",
                "--direction",
                "horizontal",
                "--cwd",
                "C:/a b",
                "--command",
                "pwsh -NoLogo",
                "--env",
                "ONE=1=2",
                "--json",
            ]),
            3,
        )
        .unwrap() else {
            panic!("control")
        };
        assert_eq!(request.op, "split");
        assert_eq!(request.pane_id, Some(7));
        assert_eq!(request.direction, Some(SplitDirection::Down));
        assert_eq!(request.cwd.as_deref(), Some("C:/a b"));
        assert_eq!(request.command.as_deref(), Some("pwsh -NoLogo"));
        assert_eq!(request.env.as_ref().unwrap()["ONE"], "1=2");
        assert!(json);
        // 裸 split:无目标(窗口侧取活跃 pane)、无方向(窗口侧默认 right)
        let Command::Control { request, json } = parse(&args(&["split"]), 3).unwrap() else {
            panic!("control")
        };
        assert_eq!(request.pane_id, None);
        assert_eq!(request.direction, None);
        assert!(!json);
        // 方向别名归一:right/vertical → Right,down/horizontal → Down
        for (label, want) in [
            ("right", SplitDirection::Right),
            ("vertical", SplitDirection::Right),
            ("down", SplitDirection::Down),
            ("horizontal", SplitDirection::Down),
        ] {
            let Command::Control { request, .. } =
                parse(&args(&["split", "--direction", label]), 3).unwrap()
            else {
                panic!("control")
            };
            assert_eq!(request.direction, Some(want), "{label}");
        }
    }

    #[test]
    fn send_target_and_literal_end_of_options() {
        let Command::Control { request, .. } = parse(
            &args(&[
                "send",
                "--pane",
                "42",
                "--literal",
                "--",
                "--text\\r",
                "中文",
            ]),
            1,
        )
        .unwrap() else {
            panic!("control")
        };
        assert_eq!(request.text.as_deref(), Some("--text\\r 中文"));
        assert_eq!(request.pane_id, Some(42));
    }

    #[test]
    fn send_keeps_command_flags_after_the_first_text_word() {
        let Command::Control { request, .. } = parse(
            &args(&[
                "send",
                "--pane=42",
                "codex",
                "--resume",
                "--json",
                "--cwd",
                "C:/work",
                "\\r",
            ]),
            1,
        )
        .unwrap() else {
            panic!("control")
        };
        assert_eq!(request.pane_id, Some(42));
        assert_eq!(
            request.text.as_deref(),
            Some("codex --resume --json --cwd C:/work \r")
        );
    }

    #[test]
    fn close_requires_exactly_one_pane_or_tab_target() {
        let Command::Control { request, .. } = parse(&args(&["close", "--pane=7"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.op, "close-pane");
        assert_eq!(request.pane_id, Some(7));
        let Command::Control { request, .. } = parse(&args(&["close", "--tab=2"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.tab, Some(2));
        // --qt 不收:Quick Terminal 不经控制面关闭
        assert!(parse(&args(&["close", "--qt"]), 1).is_err());
    }

    #[test]
    fn title_set_and_clear_are_mutually_exclusive() {
        let Command::Control { request, json } = parse(
            &args(&["title", "--pane=7", "--set", "构建流水线", "--json"]),
            1,
        )
        .unwrap() else {
            panic!("control")
        };
        assert_eq!(request.op, "set-title");
        assert_eq!(request.pane_id, Some(7));
        assert_eq!(request.title.as_deref(), Some("构建流水线"));
        assert!(json);
        let Command::Control { request, .. } = parse(&args(&["title", "--clear"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.title, None);
        assert_eq!(request.title_clear, Some(true));
        assert_eq!(request.pane_id, None, "缺省目标 = 活跃窗口的活跃标签");
        // 64 字符封顶(标签条渲染本就截断,超长标题只会挤爆 strip 缓存键)
        let long = "x".repeat(100);
        let Command::Control { request, .. } = parse(&args(&["title", "--set", &long]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(
            request
                .title
                .as_deref()
                .map(str::chars)
                .map(Iterator::count),
            Some(64)
        );
    }

    #[test]
    fn read_and_watch_have_explicit_bounded_inputs() {
        let Command::Control { request, json } = parse(
            &args(&[
                "read",
                "--qt",
                "--scrollback",
                "--lines=18446744073709551615",
                "--json",
            ]),
            2,
        )
        .unwrap() else {
            panic!("control")
        };
        assert_eq!(request.op, "read-text");
        assert_eq!(request.tab, Some(-1));
        assert_eq!(request.include_scrollback, Some(true));
        assert_eq!(request.lines, Some(usize::MAX));
        assert!(json);
        let Command::Watch { pane_id, events } = parse(
            &args(&["watch", "--pane=4", "--events", "cwd,prompt,badge"]),
            1,
        )
        .unwrap() else {
            panic!("watch")
        };
        assert_eq!(pane_id, Some(4));
        assert_eq!(events.as_deref(), Some("cwd,prompt,badge"));
    }

    #[test]
    fn window_target_flag_routes_to_specific_window() {
        // new-tab / focus / list 接受 --window <id>
        let Command::Control { request, .. } =
            parse(&args(&["new-tab", "--window", "197804", "--json"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.op, "new-tab");
        assert_eq!(request.window_id, Some(197804));

        // focus --window 满足目标要求(聚焦该窗口的活跃标签)
        let Command::Control { request, .. } =
            parse(&args(&["focus", "--window=197804"]), 2).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.window_id, Some(197804));

        let Command::Control { request, .. } =
            parse(&args(&["list", "--window=197804", "--json"]), 3).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.op, "list");
        assert_eq!(request.window_id, Some(197804));

        // 坏值与其余命令上的使用均拒绝
        for invalid in [
            vec!["new-tab", "--window", "abc"],
            vec!["new-tab", "--window", "-1"],
            vec!["send", "--window=5", "hi"],
            vec!["close", "--window=5"],
            vec!["watch", "--window=5"],
            vec!["read", "--window=5"],
        ] {
            assert!(parse(&args(&invalid), 1).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn focus_window_participates_in_target_mutex() {
        // F12-09:focus 下 --window 与 --pane/--tab/--qt 互斥,双目标一律
        // 拒绝(此前 --window 只置位不检查,`focus --pane=5 --window=9`
        // 被静默合并成"窗口 9 内的 pane 5")
        for invalid in [
            vec!["focus", "--pane=5", "--window=9"],
            vec!["focus", "--window=9", "--pane=5"],
            vec!["focus", "--qt", "--window=9"],
            vec!["focus", "--window=9", "--tab=1"],
            vec!["focus", "--window=9", "--window=10"],
        ] {
            assert!(parse(&args(&invalid), 1).is_err(), "{invalid:?}");
        }
        // 非 focus 的 --window 不参与目标互斥,维持既有形态:
        // new-tab --window=X 可带 cwd/list --window=X 照常定向
        let Command::Control { request, .. } =
            parse(&args(&["new-tab", "--window=9", "--cwd", "C:/w"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.window_id, Some(9));
        assert_eq!(request.cwd.as_deref(), Some("C:/w"));
        let Command::Control { request, .. } =
            parse(&args(&["list", "--window=9", "--json"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.window_id, Some(9));
    }

    #[test]
    fn layout_control_subcommands_parse_and_validate() {
        let Command::Control { request, json } =
            parse(&args(&["zoom", "--pane=5", "--on", "--json"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.op, "zoom");
        assert_eq!(request.pane_id, Some(5));
        assert_eq!(request.zoom, Some(true));
        assert!(json);
        assert!(parse(&args(&["zoom", "--on", "--off"]), 1).is_err());

        let Command::Control { request, .. } = parse(
            &args(&["resize-pane", "--pane=2", "--direction=left", "--delta=0.1"]),
            1,
        )
        .unwrap() else {
            panic!("control")
        };
        assert_eq!(request.op, "resize-pane");
        assert_eq!(request.resize_dir, Some(mica_core::layout::ResizeDir::Left));
        assert_eq!(request.delta, Some(0.1));
        assert!(parse(&args(&["resize-pane"]), 1).is_err());

        let Command::Control { request, .. } =
            parse(&args(&["resize-pane", "--equalize"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.equalize, Some(true));

        let Command::Control { request, .. } =
            parse(&args(&["swap-pane", "--pane=1", "--with=3"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.op, "swap-pane");
        assert_eq!(request.pane_id, Some(1));
        assert_eq!(request.target_pane_id, Some(3));

        let Command::Control { request, json } =
            parse(&args(&["break-pane", "--pane=3", "--json"]), 1).unwrap()
        else {
            panic!("control")
        };
        assert_eq!(request.op, "break-pane");
        assert_eq!(request.pane_id, Some(3));
        assert!(json);
    }
}
