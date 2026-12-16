//! 分屏布局树(M2b,spec §6):叶子 = pane,内部节点 = 二分。
//! 纯逻辑零窗口概念——矩形是 f32 抽象区,壳层负责像素换算与边框绘制。

use serde::{Deserialize, Serialize};

/// 客户区矩形(抽象单位;壳层传入像素)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

/// 分屏方向:Horizontal = 垂直分割线、左右并排;Vertical = 水平分割线、上下。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitDir {
    Horizontal,
    Vertical,
}

/// 键盘/IPC 调整分屏边界的移动方向(#191)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResizeDir {
    Left,
    Right,
    Up,
    Down,
}

impl ResizeDir {
    pub fn from_cli_label(label: &str) -> Option<Self> {
        match label {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "up" => Some(Self::Up),
            "down" => Some(Self::Down),
            _ => None,
        }
    }

    pub const fn split_dir(self) -> SplitDir {
        match self {
            Self::Left | Self::Right => SplitDir::Horizontal,
            Self::Up | Self::Down => SplitDir::Vertical,
        }
    }

    /// 方向对应 `ratio` 增量符号:Left/Up 向小移动(-1),Right/Down 向大移动(+1)。
    pub const fn ratio_sign(self) -> f32 {
        match self {
            Self::Left | Self::Up => -1.0,
            Self::Right | Self::Down => 1.0,
        }
    }
}

/// 可拖拽分割线的命中描述符(#191)。
/// `path`: 从根 `Split` 出发的左右分支路径(`false` = `first`, `true` = `second`)。
#[derive(Debug, Clone, PartialEq)]
pub struct DividerHit {
    pub path: Vec<bool>,
    pub dir: SplitDir,
    pub area: Rect,
    pub hit_rect: Rect,
}

/// 布局树。pane id 由壳层全局分配(与 tab id 空间共用单调计数亦可)。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Layout {
    Leaf(u64),
    Split {
        dir: SplitDir,
        /// first 占比(0.1..=0.9,clamp 于此)
        ratio: f32,
        first: Box<Layout>,
        second: Box<Layout>,
    },
}

const RATIO_MIN: f32 = 0.1;
const RATIO_MAX: f32 = 0.9;
fn clamp_ratio(r: f32) -> f32 {
    r.clamp(RATIO_MIN, RATIO_MAX)
}

impl Layout {
    pub fn leaf(id: u64) -> Self {
        Self::Leaf(id)
    }

    pub fn panes(&self) -> Vec<u64> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<u64>) {
        match self {
            Self::Leaf(id) => out.push(*id),
            Self::Split { first, second, .. } => {
                first.collect(out);
                second.collect(out);
            }
        }
    }

    /// 把 `target` 叶子替换为 Split{first=target 叶, second=新叶}。
    /// target 不存在 = no-op(壳层已保证存在,防御静默)。
    pub fn split(&mut self, target: u64, dir: SplitDir, new_id: u64) {
        match self {
            Self::Leaf(id) if *id == target => {
                *self = Self::Split {
                    dir,
                    ratio: 0.5,
                    first: Box::new(Self::Leaf(target)),
                    second: Box::new(Self::Leaf(new_id)),
                };
            }
            Self::Split { first, second, .. } => {
                first.split(target, dir, new_id);
                second.split(target, dir, new_id);
            }
            Self::Leaf(_) => {}
        }
    }

    /// 摘除 `target` 叶子;其父 Split 单子提升(塌缩)。返回是否摘到。
    pub fn remove(&mut self, target: u64) -> bool {
        match self {
            // 根叶子由调用方处理(标签关闭),树内不摘除根
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                if matches!(**first, Self::Leaf(t) if t == target) {
                    let promoted = std::mem::replace(second.as_mut(), Self::Leaf(0));
                    *self = promoted;
                    true
                } else if matches!(**second, Self::Leaf(t) if t == target) {
                    let promoted = std::mem::replace(first.as_mut(), Self::Leaf(0));
                    *self = promoted;
                    true
                } else {
                    first.remove(target) || second.remove(target)
                }
            }
        }
    }

    /// 递归二分求每 pane 的矩形。
    pub fn rects(&self, area: Rect) -> Vec<(u64, Rect)> {
        let mut out = Vec::new();
        self.rects_into(area, &mut out, &mut |_, _, _| {});
        out
    }

    /// Compute pane bounds and pixel-aligned rules on their shared edges.
    pub fn rects_and_dividers(&self, area: Rect, thickness: f32) -> (Vec<(u64, Rect)>, Vec<Rect>) {
        let mut panes = Vec::new();
        let mut dividers = Vec::new();
        self.rects_into(area, &mut panes, &mut |dir, area, boundary| {
            if thickness <= 0.0 || area.w <= 0.0 || area.h <= 0.0 {
                return;
            }
            let center = |start: f32, len: f32, width: f32| {
                (boundary - width * 0.5)
                    .round()
                    .clamp(start, start + (len - width))
            };
            dividers.push(match dir {
                SplitDir::Horizontal => {
                    let w = thickness.min(area.w);
                    Rect::new(center(area.x, area.w, w), area.y, w, area.h)
                }
                SplitDir::Vertical => {
                    let h = thickness.min(area.h);
                    Rect::new(area.x, center(area.y, area.h, h), area.w, h)
                }
            });
        });
        (panes, dividers)
    }

    fn rects_into(
        &self,
        area: Rect,
        out: &mut Vec<(u64, Rect)>,
        divider: &mut impl FnMut(SplitDir, Rect, f32),
    ) {
        match self {
            Self::Leaf(id) => out.push((*id, area)),
            Self::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let r = clamp_ratio(*ratio);
                match dir {
                    SplitDir::Horizontal => {
                        let (w1, w2) = (area.w * r, area.w * (1.0 - r));
                        let boundary = area.x + w1;
                        divider(*dir, area, boundary);
                        first.rects_into(Rect::new(area.x, area.y, w1, area.h), out, divider);
                        second.rects_into(Rect::new(boundary, area.y, w2, area.h), out, divider);
                    }
                    SplitDir::Vertical => {
                        let (h1, h2) = (area.h * r, area.h * (1.0 - r));
                        let boundary = area.y + h1;
                        divider(*dir, area, boundary);
                        first.rects_into(Rect::new(area.x, area.y, area.w, h1), out, divider);
                        second.rects_into(Rect::new(area.x, boundary, area.w, h2), out, divider);
                    }
                }
            }
        }
    }

    /// 调整包含 `target` 的最近 Split 的 ratio。
    /// delta 语义:正 = target 所在侧变**大**——target 在 first 则 ratio+delta,
    /// 在 second 则 ratio-delta(方向语义对用户稳定)。
    pub fn resize(&mut self, target: u64, delta: f32) {
        let _ = self.resize_inner(target, delta);
    }

    /// 正 delta = target 所在侧变大:递归进包含 target 的子树,更深节点
    /// 优先调整;到叶子的路径上的最近 Split 才动手。
    fn resize_inner(&mut self, target: u64, delta: f32) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                ratio,
                first,
                second,
                ..
            } => {
                if first.contains(target) {
                    if first.resize_inner(target, delta) {
                        return true;
                    }
                    *ratio = clamp_ratio(*ratio + delta);
                    true
                } else if second.contains(target) {
                    if second.resize_inner(target, delta) {
                        return true;
                    }
                    *ratio = clamp_ratio(*ratio - delta);
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn contains(&self, id: u64) -> bool {
        match self {
            Self::Leaf(t) => *t == id,
            Self::Split { first, second, .. } => first.contains(id) || second.contains(id),
        }
    }

    fn leaf_count(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    /// 沿包含 `target` 的祖先链查找最深匹配轴向的 `Split`,按 `dir` 方向移动分割线。
    /// `delta` 取正步长(如 0.05),越界钳制于 `0.1..=0.9`,未发生实际变化返回 `false`。
    pub fn resize_in_dir(&mut self, target: u64, dir: ResizeDir, delta: f32) -> bool {
        if !delta.is_finite() || delta <= 0.0 {
            return false;
        }
        let signed = dir.ratio_sign() * delta;
        self.resize_in_dir_inner(target, dir.split_dir(), signed)
            .unwrap_or(false)
    }

    /// 返回 `None` = 子树不含 target;`Some(true)` = 已调整;`Some(false)` = 含 target 但尚未遇到匹配轴向。
    fn resize_in_dir_inner(
        &mut self,
        target: u64,
        want_dir: SplitDir,
        signed_delta: f32,
    ) -> Option<bool> {
        match self {
            Self::Leaf(id) => (*id == target).then_some(false),
            Self::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let child_res = first
                    .resize_in_dir_inner(target, want_dir, signed_delta)
                    .or_else(|| second.resize_in_dir_inner(target, want_dir, signed_delta))?;
                if child_res {
                    return Some(true);
                }
                if *dir == want_dir {
                    let next = clamp_ratio(*ratio + signed_delta);
                    let changed = (next - *ratio).abs() > f32::EPSILON;
                    *ratio = next;
                    return Some(changed);
                }
                Some(false)
            }
        }
    }

    /// 按子树叶节点数量比例均分所有分屏比例(3 窗格均分为 1/3, 1/3, 1/3)。
    pub fn equalize(&mut self) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                ratio,
                first,
                second,
                ..
            } => {
                let c1 = first.equalize();
                let c2 = second.equalize();
                let n1 = first.leaf_count() as f32;
                let n2 = second.leaf_count() as f32;
                let target = clamp_ratio(n1 / (n1 + n2));
                let changed = (target - *ratio).abs() > f32::EPSILON;
                *ratio = target;
                c1 || c2 || changed
            }
        }
    }

    /// 原地交换两片不同叶子 ID,保留所有分屏方向与比例;任一不存在或相等则不修改并返回 `false`。
    pub fn swap_panes(&mut self, a: u64, b: u64) -> bool {
        if a == b || !self.contains(a) || !self.contains(b) {
            return false;
        }
        self.swap_unchecked(a, b);
        true
    }

    fn swap_unchecked(&mut self, a: u64, b: u64) {
        match self {
            Self::Leaf(id) => {
                if *id == a {
                    *id = b;
                } else if *id == b {
                    *id = a;
                }
            }
            Self::Split { first, second, .. } => {
                first.swap_unchecked(a, b);
                second.swap_unchecked(a, b);
            }
        }
    }

    /// 先序循环取下一个 pane id(单 pane 或找不到时返回 `None`)。
    pub fn next_pane(&self, current: u64) -> Option<u64> {
        let panes = self.panes();
        if panes.len() <= 1 {
            return None;
        }
        let pos = panes.iter().position(|&id| id == current)?;
        Some(panes[(pos + 1) % panes.len()])
    }

    /// 返回每个 `Split` 节点的分割线路径与扩展命中矩形(供鼠标拖拽 #191)。
    pub fn dividers_with_paths(&self, area: Rect, hit_thickness: f32) -> Vec<DividerHit> {
        let mut out = Vec::new();
        let mut path = Vec::new();
        self.dividers_inner(area, hit_thickness.max(1.0), &mut path, &mut out);
        out
    }

    fn dividers_inner(
        &self,
        area: Rect,
        hit_thickness: f32,
        path: &mut Vec<bool>,
        out: &mut Vec<DividerHit>,
    ) {
        let Self::Split {
            dir,
            ratio,
            first,
            second,
        } = self
        else {
            return;
        };
        let r = clamp_ratio(*ratio);
        let (r1, r2, hit_rect) = match dir {
            SplitDir::Horizontal => {
                let w1 = area.w * r;
                let w2 = area.w * (1.0 - r);
                let boundary = area.x + w1;
                let w = hit_thickness.min(area.w);
                let x = (boundary - w * 0.5).clamp(area.x, area.x + (area.w - w));
                (
                    Rect::new(area.x, area.y, w1, area.h),
                    Rect::new(boundary, area.y, w2, area.h),
                    Rect::new(x, area.y, w, area.h),
                )
            }
            SplitDir::Vertical => {
                let h1 = area.h * r;
                let h2 = area.h * (1.0 - r);
                let boundary = area.y + h1;
                let h = hit_thickness.min(area.h);
                let y = (boundary - h * 0.5).clamp(area.y, area.y + (area.h - h));
                (
                    Rect::new(area.x, area.y, area.w, h1),
                    Rect::new(area.x, boundary, area.w, h2),
                    Rect::new(area.x, y, area.w, h),
                )
            }
        };
        out.push(DividerHit {
            path: path.clone(),
            dir: *dir,
            area,
            hit_rect,
        });
        path.push(false);
        first.dividers_inner(r1, hit_thickness, path, out);
        path.pop();
        path.push(true);
        second.dividers_inner(r2, hit_thickness, path, out);
        path.pop();
    }

    /// 按路径定位 `Split` 节点并设置新比例(钳制到 `0.1..=0.9`)。
    pub fn set_ratio_at_path(&mut self, path: &[bool], new_ratio: f32) -> bool {
        if !new_ratio.is_finite() {
            return false;
        }
        let mut node = self;
        for &go_second in path {
            match node {
                Self::Split { first, second, .. } => {
                    node = if go_second { second } else { first };
                }
                Self::Leaf(_) => return false,
            }
        }
        match node {
            Self::Split { ratio, .. } => {
                let clamped = clamp_ratio(new_ratio);
                let changed = (clamped - *ratio).abs() > f32::EPSILON;
                *ratio = clamped;
                changed
            }
            Self::Leaf(_) => false,
        }
    }
}

/// 标签级布局状态:分屏二叉树 + 可选 Pane Zoom 状态(#190 / #194 快照序列化单元)。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabLayout {
    pub tree: Layout,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoomed: Option<u64>,
}

impl TabLayout {
    pub fn leaf(id: u64) -> Self {
        Self {
            tree: Layout::leaf(id),
            zoomed: None,
        }
    }

    pub fn is_zoomed(&self) -> bool {
        self.zoomed.is_some_and(|id| self.tree.contains(id))
    }

    pub fn zoomed_pane(&self) -> Option<u64> {
        self.zoomed.filter(|&id| self.tree.contains(id))
    }

    /// 切换指定 pane 的 Zoom 状态(单 pane 标签不支持 zoom,返回 `false`)。
    pub fn toggle_zoom(&mut self, target: u64) -> bool {
        if self.zoomed == Some(target) {
            self.zoomed = None;
            return true;
        }
        if self.tree.contains(target) && matches!(self.tree, Layout::Split { .. }) {
            self.zoomed = Some(target);
            true
        } else {
            false
        }
    }

    /// 显式开启/关闭指定 pane 的 Zoom 状态。返回状态是否改变。
    pub fn set_zoom(&mut self, target: u64, on: bool) -> bool {
        if on {
            if self.zoomed == Some(target) {
                return false;
            }
            if self.tree.contains(target) && matches!(self.tree, Layout::Split { .. }) {
                self.zoomed = Some(target);
                true
            } else {
                false
            }
        } else {
            self.unzoom()
        }
    }

    pub fn unzoom(&mut self) -> bool {
        self.zoomed.take().is_some()
    }

    pub fn panes(&self) -> Vec<u64> {
        self.tree.panes()
    }

    /// 新建分屏自动退出 Zoom,确保新 pane 立即可见。
    pub fn split(&mut self, target: u64, dir: SplitDir, new_id: u64) {
        self.zoomed = None;
        self.tree.split(target, dir, new_id);
    }

    /// 摘除 pane 时同步维护 Zoom 不变量(移除被 zoom 的 pane 或仅剩 1 个 pane 自动清 zoom)。
    pub fn remove(&mut self, target: u64) -> bool {
        let removed = self.tree.remove(target);
        if removed && (self.zoomed == Some(target) || matches!(self.tree, Layout::Leaf(_))) {
            self.zoomed = None;
        }
        removed
    }

    pub fn effective_rects(&self, area: Rect) -> Vec<(u64, Rect)> {
        if let Some(z) = self.zoomed_pane() {
            vec![(z, area)]
        } else {
            self.tree.rects(area)
        }
    }

    pub fn effective_rects_and_dividers(
        &self,
        area: Rect,
        thickness: f32,
    ) -> (Vec<(u64, Rect)>, Vec<Rect>) {
        if let Some(z) = self.zoomed_pane() {
            (vec![(z, area)], Vec::new())
        } else {
            self.tree.rects_and_dividers(area, thickness)
        }
    }

    pub fn effective_dividers_with_paths(&self, area: Rect, hit_thickness: f32) -> Vec<DividerHit> {
        if self.is_zoomed() {
            Vec::new()
        } else {
            self.tree.dividers_with_paths(area, hit_thickness)
        }
    }

    pub fn resize_in_dir(&mut self, target: u64, dir: ResizeDir, delta: f32) -> bool {
        if self.is_zoomed() {
            return false;
        }
        self.tree.resize_in_dir(target, dir, delta)
    }

    pub fn equalize(&mut self) -> bool {
        if self.is_zoomed() {
            return false;
        }
        self.tree.equalize()
    }

    pub fn swap_panes(&mut self, a: u64, b: u64) -> bool {
        self.tree.swap_panes(a, b)
    }

    pub fn set_ratio_at_path(&mut self, path: &[bool], ratio: f32) -> bool {
        if self.is_zoomed() {
            return false;
        }
        self.tree.set_ratio_at_path(path, ratio)
    }

    pub fn next_pane(&self, current: u64) -> Option<u64> {
        self.tree.next_pane(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_rules_share_the_split_geometry_without_resizing_panes() {
        let mut layout = Layout::leaf(1);
        layout.split(1, SplitDir::Horizontal, 2);
        layout.split(2, SplitDir::Vertical, 3);
        let area = Rect::new(8.0, 40.0, 101.0, 61.0);
        let (panes, dividers) = layout.rects_and_dividers(area, 2.0);
        assert_eq!(panes, layout.rects(area));
        assert_eq!(
            dividers,
            [
                Rect::new(58.0, 40.0, 2.0, 61.0),
                Rect::new(58.5, 70.0, 50.5, 2.0)
            ],
        );
    }

    const A: Rect = Rect::new(0.0, 0.0, 100.0, 80.0);

    #[test]
    fn single_leaf_gets_full_area() {
        let l = Layout::leaf(1);
        assert_eq!(l.rects(A), vec![(1, A)]);
        assert_eq!(l.panes(), vec![1]);
    }

    #[test]
    fn split_halves_without_overlap() {
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Horizontal, 2);
        let r = l.rects(A);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0], (1, Rect::new(0.0, 0.0, 50.0, 80.0)));
        assert_eq!(r[1], (2, Rect::new(50.0, 0.0, 50.0, 80.0)));
        // 面积守恒
        let total: f32 = r.iter().map(|(_, rc)| rc.w * rc.h).sum();
        assert!((total - 100.0 * 80.0).abs() < 1e-3);
    }

    #[test]
    fn vertical_split_stacks() {
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Vertical, 2);
        let r = l.rects(A);
        assert_eq!(r[0], (1, Rect::new(0.0, 0.0, 100.0, 40.0)));
        assert_eq!(r[1], (2, Rect::new(0.0, 40.0, 100.0, 40.0)));
    }

    #[test]
    fn nested_split_keeps_conservation() {
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Horizontal, 2);
        l.split(2, SplitDir::Vertical, 3);
        let r = l.rects(A);
        assert_eq!(r.len(), 3);
        let total: f32 = r.iter().map(|(_, rc)| rc.w * rc.h).sum();
        assert!((total - 8000.0).abs() < 1e-2);
        // 先序:1, 2, 3
        assert_eq!(l.panes(), vec![1, 2, 3]);
    }

    #[test]
    fn remove_collapses_parent() {
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Horizontal, 2);
        assert!(l.remove(1));
        assert_eq!(l, Layout::leaf(2), "second 顶上,父塌缩");
        assert!(!l.remove(2), "根叶由调用方处理");
    }

    #[test]
    fn remove_nested_promotes_sibling() {
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Horizontal, 2);
        l.split(2, SplitDir::Vertical, 3);
        assert!(l.remove(3));
        let r = l.rects(A);
        assert_eq!(r.len(), 2, "塌缩后回到二分");
        assert!((r[0].1.w - 50.0).abs() < 1e-3);
    }

    #[test]
    fn ratio_clamped() {
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Horizontal, 2);
        l.resize(1, 5.0); // target 在 first:正 delta 放大 first
        let r = l.rects(A);
        assert!((r[0].1.w - 90.0).abs() < 1e-3, "clamp 到 0.9");
        assert!((r[1].1.w - 10.0).abs() < 1e-3);
        l.resize(1, -99.0);
        let r = l.rects(A);
        assert!((r[0].1.w - 10.0).abs() < 1e-3, "clamp 到 0.1");
    }

    #[test]
    fn resize_targets_own_side_semantics() {
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Horizontal, 2);
        // target=2(在 second):正 delta 放大 second = ratio 减小
        l.resize(2, 0.3);
        let r = l.rects(A);
        assert!((r[1].1.w - 80.0).abs() < 1e-3, "second 放大到 80");
        assert!((r[0].1.w - 20.0).abs() < 1e-3);
    }

    #[test]
    fn resize_nested_targets_nearest_split() {
        // 1 | (2 / 3):调 target=3 放大 3 → 只动内层,外层不动
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Horizontal, 2);
        l.split(2, SplitDir::Vertical, 3);
        l.resize(3, 0.2);
        let r = l.rects(A);
        assert!((r[0].1.w - 50.0).abs() < 1e-3, "外层不动");
        assert!((r[2].1.h - 0.7 * 80.0).abs() < 1e-3, "内层 3 占七成");
        assert!((r[1].1.h - 0.3 * 80.0).abs() < 1e-3);
    }

    #[test]
    fn split_missing_target_is_noop() {
        let mut l = Layout::leaf(1);
        l.split(99, SplitDir::Horizontal, 2);
        assert_eq!(l, Layout::leaf(1));
    }

    #[test]
    fn tab_layout_zoom_preserves_tree_and_clears_on_split_or_remove() {
        let mut tl = TabLayout::leaf(1);
        assert!(!tl.toggle_zoom(1), "single pane cannot zoom");
        tl.split(1, SplitDir::Horizontal, 2);
        tl.split(2, SplitDir::Vertical, 3);
        assert!(tl.toggle_zoom(2));
        assert!(tl.is_zoomed());
        assert_eq!(tl.zoomed_pane(), Some(2));
        assert_eq!(tl.effective_rects(A), vec![(2, A)]);
        assert!(tl.effective_dividers_with_paths(A, 6.0).is_empty());

        // 再次 toggle 无损还原三窗格树
        assert!(tl.toggle_zoom(2));
        assert!(!tl.is_zoomed());
        assert_eq!(tl.effective_rects(A).len(), 3);

        // split 自动解除 zoom
        assert!(tl.set_zoom(1, true));
        tl.split(1, SplitDir::Vertical, 4);
        assert!(!tl.is_zoomed());

        // remove 被 zoom 的 pane 自动解除 zoom
        assert!(tl.set_zoom(4, true));
        assert!(tl.remove(4));
        assert!(!tl.is_zoomed());

        // serde 快照往返
        assert!(tl.set_zoom(2, true));
        let json = serde_json::to_string(&tl).unwrap();
        let back: TabLayout = serde_json::from_str(&json).unwrap();
        assert_eq!(back, tl);
    }

    #[test]
    fn resize_in_dir_and_equalize_and_swap_and_divider_paths() {
        let mut l = Layout::leaf(1);
        l.split(1, SplitDir::Horizontal, 2);
        l.split(2, SplitDir::Horizontal, 3);
        // 初始 1=50, 2=25, 3=25; equalize 按叶数 1:2 -> 33.3, 33.3, 33.3
        assert!(l.equalize());
        let r = l.rects(Rect::new(0.0, 0.0, 300.0, 100.0));
        assert!((r[0].1.w - 100.0).abs() < 1e-2);
        assert!((r[1].1.w - 100.0).abs() < 1e-2);
        assert!((r[2].1.w - 100.0).abs() < 1e-2);

        // 方向调整: 在 1 | (2 / 3) 里对 3 调水平方向应越过内层 Vertical 调外层 Horizontal
        let mut nested = Layout::leaf(1);
        nested.split(1, SplitDir::Horizontal, 2);
        nested.split(2, SplitDir::Vertical, 3);
        assert!(nested.resize_in_dir(3, ResizeDir::Right, 0.1));
        let rn = nested.rects(A);
        assert!((rn[0].1.w - 60.0).abs() < 1e-2);

        // swap_panes
        assert!(!nested.swap_panes(1, 99));
        assert_eq!(nested.panes(), vec![1, 2, 3]);
        assert!(nested.swap_panes(1, 3));
        assert_eq!(nested.panes(), vec![3, 2, 1]);
        assert_eq!(nested.next_pane(3), Some(2));
        assert_eq!(nested.next_pane(1), Some(3));

        // divider paths + drag ratio update
        let divs = nested.dividers_with_paths(A, 6.0);
        assert_eq!(divs.len(), 2);
        assert_eq!(divs[0].path, Vec::<bool>::new());
        assert_eq!(divs[1].path, vec![true]);
        assert!(nested.set_ratio_at_path(&divs[1].path, 0.25));
        let rn2 = nested.rects(A);
        assert!((rn2[1].1.h - 20.0).abs() < 1e-2);
        assert!((rn2[2].1.h - 60.0).abs() < 1e-2);
    }
}
