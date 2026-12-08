//! 广播输入核心状态(#193):当前标签多窗格同步发送按键。
//! 纯逻辑无 GUI:开关/显式目标集合/裁剪/目标解析,实际分发是壳层职责。

use std::collections::HashSet;

/// 广播输入状态(#193)。`targets` 为空 = 广播到标签内全部存活窗格;
/// 非空 = 显式 pane_id 子集(去重保序)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BroadcastState {
    enabled: bool,
    targets: Vec<u64>,
}

impl BroadcastState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 翻转开关;关闭时清空显式目标。返回翻转后的 enabled。
    pub fn toggle(&mut self) -> bool {
        self.enabled = !self.enabled;
        if !self.enabled {
            self.targets.clear();
        }
        self.enabled
    }

    /// 设置开关;关闭时清空显式目标。
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !self.enabled {
            self.targets.clear();
        }
    }

    /// 设置显式目标子集(去重保序);空集 = 关闭广播并清空目标。
    pub fn set_targets(&mut self, pane_ids: Vec<u64>) {
        if pane_ids.is_empty() {
            self.enabled = false;
            self.targets.clear();
            return;
        }
        let mut seen = HashSet::new();
        self.targets = pane_ids.into_iter().filter(|id| seen.insert(*id)).collect();
        self.enabled = true;
    }

    pub fn explicit_targets(&self) -> &[u64] {
        &self.targets
    }

    /// 窗格关闭后裁剪:移除不在 `live_panes` 中的目标。安全规则:
    /// 存活窗格 ≤ 1 时直接关闭广播(关分屏不让广播静默挂在单窗格上);
    /// 显式子集裁剪后为空同样关闭。
    pub fn prune_after_close(&mut self, live_panes: &[u64]) {
        if live_panes.len() <= 1 {
            self.enabled = false;
            self.targets.clear();
            return;
        }
        let was_nonempty = !self.targets.is_empty();
        self.targets.retain(|id| live_panes.contains(id));
        if was_nonempty && self.targets.is_empty() {
            self.enabled = false;
        }
    }

    /// 解析实际发送目标:
    /// - 未启用:仅聚焦窗格(须存活);
    /// - 启用 + 空目标:全部存活窗格;
    /// - 启用 + 显式子集:`live_panes` 与 targets 的交集(保 live_panes 序),
    ///   交集为空时退回聚焦窗格。
    pub fn target_panes(&self, live_panes: &[u64], focused: Option<u64>) -> Vec<u64> {
        if !self.enabled {
            return focused
                .filter(|id| live_panes.contains(id))
                .into_iter()
                .collect();
        }
        if self.targets.is_empty() {
            return live_panes.to_vec();
        }
        let hit: Vec<u64> = live_panes
            .iter()
            .copied()
            .filter(|id| self.targets.contains(id))
            .collect();
        if hit.is_empty() {
            focused
                .filter(|id| live_panes.contains(id))
                .into_iter()
                .collect()
        } else {
            hit
        }
    }

    /// 当前广播实际命中的存活窗格数(未启用 = 0)。
    pub fn active_count(&self, live_panes: &[u64]) -> usize {
        if !self.enabled {
            return 0;
        }
        if self.targets.is_empty() {
            live_panes.len()
        } else {
            live_panes
                .iter()
                .filter(|id| self.targets.contains(id))
                .count()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_disabled_and_targets_nothing() {
        let bs = BroadcastState::new();
        assert!(!bs.is_enabled());
        assert!(bs.explicit_targets().is_empty());
        assert_eq!(bs.active_count(&[1, 2, 3]), 0);
    }

    #[test]
    fn toggle_flips_and_off_clears_targets() {
        let mut bs = BroadcastState::new();
        assert!(bs.toggle(), "首次 toggle 开");
        assert!(bs.is_enabled());
        bs.set_targets(vec![7, 9]);
        assert!(!bs.toggle(), "再次 toggle 关");
        assert!(!bs.is_enabled());
        assert!(bs.explicit_targets().is_empty(), "关闭清空显式目标");
    }

    #[test]
    fn set_enabled_false_clears_targets() {
        let mut bs = BroadcastState::new();
        bs.set_targets(vec![1, 2]);
        bs.set_enabled(false);
        assert!(!bs.is_enabled());
        assert!(bs.explicit_targets().is_empty());
    }

    #[test]
    fn all_pane_broadcast_targets_every_live_pane() {
        let mut bs = BroadcastState::new();
        bs.set_enabled(true);
        assert!(bs.explicit_targets().is_empty(), "空目标 = 全部窗格");
        assert_eq!(bs.target_panes(&[3, 1, 2], Some(1)), vec![3, 1, 2]);
        assert_eq!(bs.active_count(&[3, 1, 2]), 3);
    }

    #[test]
    fn disabled_targets_only_focused_live_pane() {
        let bs = BroadcastState::new();
        assert_eq!(bs.target_panes(&[1, 2], Some(2)), vec![2]);
        assert!(
            bs.target_panes(&[1, 2], Some(9)).is_empty(),
            "聚焦死窗格丢弃"
        );
        assert!(bs.target_panes(&[1, 2], None).is_empty());
    }

    #[test]
    fn explicit_subset_dedups_and_preserves_order() {
        let mut bs = BroadcastState::new();
        bs.set_targets(vec![5, 3, 5, 1, 3]);
        assert!(bs.is_enabled(), "非空目标自动开启");
        assert_eq!(bs.explicit_targets(), &[5, 3, 1]);
        // 交集保 live_panes 序。
        assert_eq!(bs.target_panes(&[1, 2, 3, 4], None), vec![1, 3]);
        assert_eq!(bs.active_count(&[1, 2, 3, 4]), 2);
    }

    #[test]
    fn empty_targets_input_disables_broadcast() {
        let mut bs = BroadcastState::new();
        bs.set_enabled(true);
        bs.set_targets(vec![]);
        assert!(!bs.is_enabled());
        assert!(bs.explicit_targets().is_empty());
    }

    #[test]
    fn explicit_subset_empty_intersection_falls_back_to_focus() {
        let mut bs = BroadcastState::new();
        bs.set_targets(vec![8, 9]);
        assert_eq!(
            bs.target_panes(&[1, 2], Some(2)),
            vec![2],
            "无存活交集退回聚焦窗格"
        );
        assert_eq!(bs.active_count(&[1, 2]), 0);
    }

    #[test]
    fn prune_disables_when_at_most_one_pane_remains() {
        let mut bs = BroadcastState::new();
        bs.set_enabled(true);
        bs.prune_after_close(&[4]);
        assert!(!bs.is_enabled(), "单窗格解除广播");
        assert!(bs.explicit_targets().is_empty());

        let mut bs = BroadcastState::new();
        bs.set_targets(vec![1, 2]);
        bs.prune_after_close(&[]);
        assert!(!bs.is_enabled());
        assert!(bs.explicit_targets().is_empty());
    }

    #[test]
    fn prune_disables_when_explicit_subset_empties() {
        let mut bs = BroadcastState::new();
        bs.set_targets(vec![1, 2]);
        bs.prune_after_close(&[2, 3]);
        assert!(bs.is_enabled(), "目标 2 仍存活");
        assert_eq!(bs.explicit_targets(), &[2]);
        bs.prune_after_close(&[3, 4]);
        assert!(!bs.is_enabled(), "显式目标全部关闭");
        assert!(bs.explicit_targets().is_empty());
    }

    #[test]
    fn prune_keeps_all_pane_mode_armed_on_survivors() {
        let mut bs = BroadcastState::new();
        bs.set_enabled(true);
        bs.prune_after_close(&[2, 3]);
        assert!(bs.is_enabled(), "全窗格模式在多窗格存活时保持");
        assert!(bs.explicit_targets().is_empty());
        assert_eq!(bs.target_panes(&[2, 3], None), vec![2, 3]);
    }
}
