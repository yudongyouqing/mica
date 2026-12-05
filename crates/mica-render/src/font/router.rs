//! 字形路由:字符+样式 → 图集几何。DirectWrite 实现见 dwrite.rs;
//! 测试用 Fake(见 frame::tests)。

use super::GlyphStyle;

/// 一个已就位的字形:uv 为图集纹素坐标,offset 相对格左上。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphInfo {
    pub uv: [f32; 4],
    pub size_px: [f32; 2],
    pub offset_px: [f32; 2],
    /// 彩色字形(COLR,M2b/T3):位图带原色,渲染实例 fg 必须填白让原色
    /// 直通(shader: mix(bg, tex.rgb * fg, tex.a))。灰度字形恒 false。
    pub color: bool,
}

/// shaping 的逐 cluster 布局(见 GlyphRouter::route_run)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClusterLayout {
    /// 该 cluster 吞掉的字符数
    pub len: usize,
    /// Some = 合成字形(连字);None = 常规字符(len 必为 1)
    pub glyph: Option<GlyphInfo>,
}

pub trait GlyphRouter {
    /// Natural advance for proportional UI labels. Terminal grid layout never
    /// uses this; routers without font metrics retain the legacy fallback.
    fn ui_advance(&mut self, _ch: char) -> Option<f32> {
        None
    }
    /// 整段 shaping(M2b/T4 连字):同 style 的连续字符段一次性整形,
    /// 返回逐 cluster 布局(长度恒等于 chars;sum(len) == chars.len())。
    /// `len == 1 且 glyph == None` = 常规字符,调用方走逐字路由(缓存路径);
    /// `len >= 2 且 Some` = 连字 cluster,合成字形由首格承载、宽为 cluster 总宽。
    /// 返回 None(外层)= 不支持 shaping,整段逐字。
    fn route_run(
        &mut self,
        _chars: &[char],
        _style: super::GlyphStyle,
    ) -> Option<Vec<ClusterLayout>> {
        None
    }

    /// 仅当字符段内实际产生连字合并时返回 `Some(clusters)`;无连字时返回 `None`,
    /// 令渲染热路径直接走 O(L) 线性逐字路由,免去 99% 常规词段的 `Vec<ClusterLayout>` 克隆。
    fn route_run_ligatures(
        &mut self,
        chars: &[char],
        style: super::GlyphStyle,
    ) -> Option<Vec<ClusterLayout>> {
        self.route_run(chars, style)
    }

    /// 字体链是否启用连字 shaping。默认 true 保持向后兼容;不支持连字的
    /// router 返回 false 可让 `build_row_into` 跳过 run 切分直接单遍发射。
    fn has_ligatures(&self) -> bool {
        true
    }

    /// 路由一个字符+样式到图集条目;同 (char, style) 必须命中缓存同值。
    /// 空格与未知字符由实现者决定(通常路由到空白或 .notdef)。
    fn route(&mut self, ch: char, style: GlyphStyle) -> GlyphInfo;
}

/// Byte-accounted O(1)-amortized CLOCK (second-chance) cache.
/// Hot hits are read-only once referenced (single HashMap lookup, zero pointer chasing),
/// while eviction runs in O(1) amortized time instead of scanning the entire map.
#[cfg(any(windows, test))]
pub(crate) struct BoundedCache<K, V> {
    entries: std::collections::HashMap<K, (V, bool, usize)>,
    ring: Vec<K>,
    hand: usize,
    limit: usize,
    max_entries: usize,
    permit: super::atlas::BytePermit,
}

#[cfg(any(windows, test))]
impl<K: Clone + Eq + std::hash::Hash, V> BoundedCache<K, V> {
    pub(crate) fn new(
        limit: usize,
        max_entries: usize,
        budget: std::sync::Arc<super::atlas::ByteBudget>,
    ) -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            ring: Vec::new(),
            hand: 0,
            limit,
            max_entries,
            permit: budget.reserve(0).expect("zero-byte reservation"),
        }
    }

    #[inline]
    pub(crate) fn get(&mut self, key: &K) -> Option<&V> {
        self.get_borrowed(key)
    }

    /// Zero-allocation borrowed lookup (e.g. querying `Box<[char]>` with `&[char]`).
    #[inline]
    pub(crate) fn get_borrowed<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + std::hash::Hash + ?Sized,
    {
        let (value, referenced, _) = self.entries.get_mut(key)?;
        if !*referenced {
            *referenced = true;
        }
        Some(value)
    }

    pub(crate) fn insert(&mut self, key: K, value: V, bytes: usize) {
        if bytes > self.limit || self.max_entries == 0 {
            return;
        }
        if let Some((_, _, old_bytes)) = self.entries.remove(&key) {
            self.permit.shrink(old_bytes);
            if let Some(pos) = self.ring.iter().position(|k| k == &key) {
                self.ring.swap_remove(pos);
                if self.hand > pos {
                    self.hand -= 1;
                }
            }
        }
        while self.entries.len() >= self.max_entries || self.permit.bytes() + bytes > self.limit {
            if self.entries.is_empty() {
                break;
            }
            self.evict_one();
        }
        while !self.permit.grow(bytes) {
            if self.entries.is_empty() {
                return;
            }
            self.evict_one();
        }
        self.ring.push(key.clone());
        self.entries.insert(key, (value, false, bytes));
    }

    fn evict_one(&mut self) {
        while !self.ring.is_empty() {
            if self.hand >= self.ring.len() {
                self.hand = 0;
            }
            let key = &self.ring[self.hand];
            let Some((_, referenced, _)) = self.entries.get_mut(key) else {
                self.ring.swap_remove(self.hand);
                continue;
            };
            if *referenced {
                *referenced = false;
                self.hand += 1;
                continue;
            }
            let victim = self.ring.swap_remove(self.hand);
            if let Some((_, _, bytes)) = self.entries.remove(&victim) {
                self.permit.shrink(bytes);
            }
            return;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.ring.clear();
        self.ring.shrink_to_fit();
        self.hand = 0;
        self.permit.shrink(self.permit.bytes());
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::font::atlas::ByteBudget;
    #[test]
    fn lru_hits_protect_hot_keys_and_process_quota_is_returned() {
        let budget = ByteBudget::new(1024);
        let mut cache = BoundedCache::new(1024, 2, budget.clone());
        cache.insert(1, "hot", 512);
        cache.insert(2, "cold", 512);
        assert_eq!(cache.get(&1), Some(&"hot"));
        cache.insert(3, "new", 512);
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.get(&1), Some(&"hot"));
        assert!(budget.used() <= 1024);
        let mut other = BoundedCache::new(1024, 2, budget.clone());
        other.insert(4, "uncached", 512);
        assert_eq!(other.len(), 0);
        cache.clear();
        assert_eq!(budget.used(), 0);
        other.insert(4, "retained", 512);
        assert_eq!(other.get(&4), Some(&"retained"));
        drop(other);
        assert_eq!(budget.used(), 0);
    }
    #[test]
    fn unique_large_values_obey_bytes_even_below_entry_limit() {
        let budget = ByteBudget::new(4096);
        let mut cache = BoundedCache::new(4096, 1024, budget.clone());
        for key in 0..100 {
            cache.insert(key, vec![key; 700], 1212);
        }
        assert!(cache.len() <= 3);
        assert!(budget.used() <= 4096);
        cache.insert(200, vec![0; 9000], 9512);
        assert_eq!(cache.get(&200), None);
    }

    #[test]
    fn borrowed_slice_lookup_updates_lru_without_allocating_key() {
        let budget = ByteBudget::new(4096);
        let mut cache: BoundedCache<Box<[char]>, Option<u32>> =
            BoundedCache::new(4096, 2, budget.clone());
        let a: Box<[char]> = ['f', 'o', 'o'].into();
        let b: Box<[char]> = ['b', 'a', 'r'].into();
        let c: Box<[char]> = ['b', 'a', 'z'].into();
        cache.insert(a, Some(1), 64);
        cache.insert(b, None, 64);
        assert_eq!(cache.get_borrowed(&['f', 'o', 'o'][..]), Some(&Some(1)));
        cache.insert(c, Some(3), 64);
        assert_eq!(cache.get_borrowed(&['b', 'a', 'r'][..]), None);
        assert_eq!(cache.get_borrowed(&['f', 'o', 'o'][..]), Some(&Some(1)));
        assert_eq!(cache.get_borrowed(&['b', 'a', 'z'][..]), Some(&Some(3)));
    }
}
