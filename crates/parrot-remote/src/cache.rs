//! F7 · 节点缓存 + RESOLVE/INVALIDATE 处理（DEV_05 §6 / 07 §3.2 ④）。
//!
//! 解析管线：miss/stale → RESOLVE_Q → Directory/border 代理 → RESOLVE_R
//! → 写缓存 → 直连；直连失败回源一次 → 仍失败中继降级（F1 降级链）。
//!
//! 三态（07 §6.4）：Fresh（TTL 60s 内）/ Stale（过期但可用 + 降级标记）/
//! Invalid（INVALIDATE 置位——必须重解析）。

use crate::transport::FrameSender;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 缓存三态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheState {
    /// TTL 内——直接命中。
    Fresh,
    /// 过期但目录不可达时续服务（300s 窗口——07 §9 降级）。
    Stale,
    /// INVALIDATE 置位——下次必须 RESOLVE。
    Invalid,
}

/// 缓存条目。
#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub endpoints: Vec<String>,
    pub version: u64,
    pub state: CacheState,
    pub fetched_at: Instant,
    pub ttl: Duration,
    /// S2 LRU 逻辑时钟（put/get 推进）。
    pub lru: u64,
}

impl CacheEntry {
    fn state_at(&self, now: Instant, stale_window: Duration) -> CacheState {
        let age = now.saturating_duration_since(self.fetched_at);
        if self.state == CacheState::Invalid {
            CacheState::Invalid
        } else if age <= self.ttl {
            CacheState::Fresh
        } else if age <= stale_window {
            CacheState::Stale
        } else {
            CacheState::Invalid
        }
    }
}

/// 目录解析缓存（前缀/节点 → 端点集）。
///
/// S2（DEV_06 §2）：工作集管理——容量上限 + LRU 淘汰 + 命中/穿透统计。
pub struct ResolveCache {
    entries: HashMap<Arc<str>, Record>,
    directories: HashMap<Arc<str>, Arc<str>>,
    // Invalid records sort first; the sequence orders each class by recency.
    order: BTreeMap<(bool, u64), Arc<str>>,
    byte_limit: usize,
    used_bytes: usize,
    values: usize,
    /// Fresh 窗口（TTL）。
    pub ttl: Duration,
    /// Stale 续服务窗口（Directory 全灭兜底——07 §9）。
    pub stale_window: Duration,
    /// S2 工作集容量上限（默认 65536——07 §14.4 缓存工作集上限）。
    pub capacity: usize,
    /// LRU 时钟（单调递增——put/get 推进）。
    lru_clock: u64,
    /// 命中统计（S2 观测——命中率门禁 ≥90% 用）。
    hits: u64,
    misses: u64,
}

struct Record {
    entry: CacheEntry,
    floor_only: bool,
    bytes: usize,
    directory: Option<Box<DirectorySource>>,
}

struct DirectorySource {
    node: Arc<str>,
    issuer: FrameSender,
}

impl Record {
    fn rank(&self) -> (bool, u64) {
        (self.entry.state != CacheState::Invalid, self.entry.lru)
    }
}

impl Default for ResolveCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            directories: HashMap::new(),
            order: BTreeMap::new(),
            byte_limit: parrot_config::Defaults::resolve_cache_bytes(),
            used_bytes: 0,
            values: 0,
            ttl: Duration::from_secs(60),
            stale_window: Duration::from_secs(
                parrot_config::Defaults::resolve_cache_stale_window_s(),
            ),
            capacity: parrot_config::Defaults::resolve_cache_capacity(),
            lru_clock: 0,
            hits: 0,
            misses: 0,
        }
    }
}

/// S2 缓存命中率观测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    /// 命中率（万分比——整数避免浮点不稳）。
    pub hit_ratio_permille: u64,
}

impl CacheStats {
    pub fn hit_ratio_percent(&self) -> f64 {
        let total = self.hits as u128 + self.misses as u128;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 * 100.0 / total as f64
        }
    }
}

impl ResolveCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// S2：容量显式构造。
    pub fn with_capacity(capacity: usize) -> Self {
        Self::with_limits(capacity, parrot_config::Defaults::resolve_cache_bytes())
    }

    pub fn with_limits(capacity: usize, byte_limit: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            byte_limit,
            ..Default::default()
        }
    }

    /// Record sizes, key bytes and allocated endpoint storage. Allocator
    /// overhead and map indexes are separately bounded by the record limit.
    pub fn retained_bytes(&self) -> usize {
        self.used_bytes
    }

    pub(crate) fn version_floor(&self, key: &str) -> u64 {
        self.entries.get(key).map_or(0, |r| r.entry.version)
    }

    /// S2：命中统计快照。
    pub fn stats(&self) -> CacheStats {
        let total = self.hits as u128 + self.misses as u128;
        CacheStats {
            hits: self.hits,
            misses: self.misses,
            hit_ratio_permille: (self.hits as u128 * 1000).checked_div(total).unwrap_or(0) as u64,
        }
    }

    /// S2：LRU 驱动（put/get 推进逻辑时钟）。
    fn tick_lru(&mut self) -> u64 {
        // Rebase before overflow: cache lookup is administrative data-plane
        // work and must never panic after a long-lived process wraps its LRU.
        if self.lru_clock == u64::MAX {
            self.lru_clock = 0;
            for (_, key) in std::mem::take(&mut self.order) {
                self.lru_clock += 1;
                let record = self.entries.get_mut(&key).expect("indexed cache entry");
                record.entry.lru = self.lru_clock;
                self.order.insert(record.rank(), key);
            }
        }
        self.lru_clock = self.lru_clock.saturating_add(1);
        self.lru_clock
    }

    fn remove(&mut self, key: &str) {
        if let Some(record) = self.entries.remove(key) {
            if let Some(source) = &record.directory {
                if self
                    .directories
                    .get(&source.node)
                    .is_some_and(|owner| owner.as_ref() == key)
                {
                    self.directories.remove(&source.node);
                }
            }
            self.order.remove(&record.rank());
            self.used_bytes -= record.bytes;
            self.values -= usize::from(!record.floor_only);
        }
    }

    fn store(
        &mut self,
        key: &str,
        mut entry: CacheEntry,
        mut floor_only: bool,
        mut directory: Option<Box<DirectorySource>>,
    ) {
        let base = key.len() + std::mem::size_of::<Record>();
        let mut bytes = base
            + directory
                .as_ref()
                .map_or(0, |s| s.node.len() + std::mem::size_of::<DirectorySource>())
            + entry.endpoints.capacity() * std::mem::size_of::<String>()
            + entry.endpoints.iter().map(String::capacity).sum::<usize>();
        self.remove(key);
        if bytes > self.byte_limit {
            // Return the authoritative result to the caller, but retire an
            // older cached route even when the replacement cannot be retained.
            entry.endpoints = Vec::new();
            entry.state = CacheState::Invalid;
            floor_only = true;
            directory = None;
            bytes = base;
        }
        if bytes > self.byte_limit || self.capacity == 0 {
            return;
        }
        entry.lru = self.tick_lru();
        let key: Arc<str> = Arc::from(key);
        if let Some(source) = &directory {
            self.directories.insert(source.node.clone(), key.clone());
        }
        let record = Record {
            entry,
            floor_only,
            bytes,
            directory,
        };
        self.order.insert(record.rank(), key.clone());
        self.entries.insert(key, record);
        self.used_bytes += bytes;
        self.values += usize::from(!floor_only);
        while self.entries.len() > self.capacity || self.used_bytes > self.byte_limit {
            let victim = self
                .order
                .first_key_value()
                .expect("over capacity")
                .1
                .clone();
            self.remove(&victim);
        }
    }

    /// 查询：返回 (endpoints, state)——Invalid/miss 返回 None（须 RESOLVE）。
    ///
    /// 注意 Stale 命中也返回（可用 + 降级标记——调用方决定是否回源）。
    /// S2：命中/穿透计数（Invalid 视为穿透）。
    pub fn get(&mut self, key: &str, now: Instant) -> Option<(&[String], CacheState)> {
        let lru = self.tick_lru();
        // 真 miss（key 不存在）也计穿透——命中率观测完整
        let Some(record) = self.entries.get_mut(key) else {
            self.misses = self.misses.saturating_add(1);
            return None;
        };
        let indexed_key = self
            .order
            .remove(&record.rank())
            .expect("indexed cache entry");
        record.entry.lru = lru;
        self.order.insert(record.rank(), indexed_key);
        let e = &record.entry;
        let st = e.state_at(now, self.stale_window);
        match st {
            CacheState::Fresh | CacheState::Stale => {
                self.hits = self.hits.saturating_add(1);
                Some((&e.endpoints, st))
            }
            CacheState::Invalid => {
                self.misses = self.misses.saturating_add(1);
                None
            }
        }
    }

    /// RESOLVE_R 回写（Fetched）。
    pub fn put(
        &mut self,
        key: impl Into<String>,
        endpoints: Vec<String>,
        version: u64,
        now: Instant,
    ) {
        self.put_with_ttl(key, endpoints, version, self.ttl, now);
    }

    pub fn put_with_ttl(
        &mut self,
        key: impl Into<String>,
        endpoints: Vec<String>,
        version: u64,
        ttl: Duration,
        now: Instant,
    ) {
        self.put_mapping(&key.into(), endpoints, version, ttl, now, None);
    }

    pub(crate) fn put_response(
        &mut self,
        scoped_key: &str,
        node: &str,
        entry: &crate::roles::directory::DirEntry,
        issuer: &FrameSender,
        now: Instant,
    ) {
        let source = issuer.is_directory_authority().then(|| {
            Box::new(DirectorySource {
                node: node.into(),
                issuer: issuer.clone(),
            })
        });
        self.put_mapping(
            scoped_key,
            entry.endpoints.clone(),
            entry.version,
            Duration::from_secs(entry.ttl_s.into()),
            now,
            source,
        );
    }

    pub(crate) fn directory_for(&self, node: &str, now: Instant) -> Option<FrameSender> {
        let record = self.entries.get(self.directories.get(node)?)?;
        let source = record.directory.as_ref()?;
        (record.entry.state_at(now, self.stale_window) != CacheState::Invalid)
            .then(|| source.issuer.clone())
    }

    pub(crate) fn matches_connection(&self, key: &str, issuer: &FrameSender) -> bool {
        self.entries
            .get(key)
            .and_then(|r| r.directory.as_ref())
            .is_some_and(|s| s.issuer.same_connection(issuer))
    }

    fn put_mapping(
        &mut self,
        key: &str,
        endpoints: Vec<String>,
        version: u64,
        ttl: Duration,
        now: Instant,
        directory: Option<Box<DirectorySource>>,
    ) {
        if version < self.version_floor(key) {
            return;
        }
        if ttl.is_zero() {
            self.store_invalid(key, version, true);
            return;
        }
        self.store(
            key,
            CacheEntry {
                endpoints,
                version,
                state: CacheState::Fresh,
                fetched_at: now,
                ttl,
                lru: 0,
            },
            false,
            directory,
        );
    }

    /// INVALIDATE 推送（Directory 条目变更 → 订阅节点）。
    pub fn invalidate(&mut self, key: &str) {
        if let Some(r) = self.entries.get(key) {
            self.store_invalid(key, r.entry.version, r.floor_only);
        }
    }

    fn store_invalid(&mut self, key: &str, version: u64, floor_only: bool) {
        self.store(
            key,
            CacheEntry {
                endpoints: Vec::new(),
                version,
                state: CacheState::Invalid,
                fetched_at: Instant::now(),
                ttl: Duration::ZERO,
                lru: 0,
            },
            floor_only,
            None,
        );
    }

    /// Apply an invalidation only when it is at least as new as the cached
    /// directory version. Older control frames can arrive after a newer
    /// resolve response on a different connection and must not erase it.
    pub fn invalidate_versioned(&mut self, key: &str, version: u64) {
        if version >= self.version_floor(key) {
            let floor_only = self.entries.get(key).is_none_or(|r| r.floor_only);
            self.store_invalid(key, version, floor_only);
        }
    }

    /// 批量失效（前缀匹配——Directory BorderDeclare/Remove 级联）。
    pub fn invalidate_prefix(&mut self, prefix: &str) -> usize {
        let hits: Vec<Arc<str>> = self
            .entries
            .iter()
            .filter(|(key, r)| !r.floor_only && key.starts_with(prefix))
            .map(|(key, _)| key.clone())
            .collect();
        for k in &hits {
            self.invalidate(k);
        }
        hits.len()
    }

    pub fn len(&self) -> usize {
        self.values
    }

    pub fn is_empty(&self) -> bool {
        self.values == 0
    }
}

/// 解析管线决策（07 §3.2 ④——纯函数便于矩阵测试）。
///
/// 返回需执行的动作序列：直连 / 回源后直连 / 中继降级。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveAction {
    /// 缓存 Fresh——零网络开销直接连（性能预算 §12 最后一行）。
    DirectCache { endpoint: String },
    /// Stale——先试直连（快路径），失败再走 ResolveThen。
    TryDirectElseResolve { endpoint: String },
    /// Invalid/miss——RESOLVE_Q 回源。
    Resolve { key: String },
    /// 缓存空端点集——中继降级（F1）。
    RelayFallback { key: String },
}

pub fn resolve_decision(cache: &mut ResolveCache, key: &str, now: Instant) -> ResolveAction {
    let got = cache.get(key, now);
    match got {
        Some((endpoints, CacheState::Fresh)) => match endpoints.first() {
            Some(ep) => ResolveAction::DirectCache {
                endpoint: ep.clone(),
            },
            None => ResolveAction::RelayFallback { key: key.into() },
        },
        Some((endpoints, CacheState::Stale)) => match endpoints.first() {
            Some(ep) => ResolveAction::TryDirectElseResolve {
                endpoint: ep.clone(),
            },
            None => ResolveAction::RelayFallback { key: key.into() },
        },
        // Invalid / miss（get 返回 None）
        Some((_, CacheState::Invalid)) | None => ResolveAction::Resolve { key: key.into() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // F7：三态流转（Fresh → Stale → Invalid）
    #[test]
    fn cache_state_transitions() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("parrot://n1", vec!["tcp://1.1.1.1:7".into()], 1, t0);
        // Fresh：TTL 60s 内
        assert_eq!(
            c.get("parrot://n1", t0 + Duration::from_secs(30))
                .unwrap()
                .1,
            CacheState::Fresh
        );
        // Stale：60s..300s（可用 + 降级标记）
        assert_eq!(
            c.get("parrot://n1", t0 + Duration::from_secs(120))
                .unwrap()
                .1,
            CacheState::Stale
        );
        // 超 300s 窗口 → Invalid（须重解析）
        assert!(c
            .get("parrot://n1", t0 + Duration::from_secs(301))
            .is_none());
    }

    #[test]
    fn clock_rollback_is_fresh_and_lru_overflow_rebases_without_panic() {
        let mut c = ResolveCache::with_capacity(2);
        let fetched = Instant::now() + Duration::from_secs(10);
        c.put("future", vec!["tcp://future:1".into()], 1, fetched);
        assert_eq!(
            c.get("future", fetched - Duration::from_secs(1)).unwrap().1,
            CacheState::Fresh
        );
        c.lru_clock = u64::MAX;
        c.put("a", vec!["tcp://a:1".into()], 2, fetched);
        c.put("b", vec!["tcp://b:1".into()], 3, fetched);
        assert_eq!(c.len(), 2);
        assert!(c.get("b", fetched).is_some());
    }

    // F7：resolve_cache_hit_zero_rtt（命中零网络开销）
    #[test]
    fn resolve_cache_hit_zero_rtt() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("parrot://n1", vec!["tcp://1.1.1.1:7".into()], 1, t0);
        assert_eq!(
            resolve_decision(&mut c, "parrot://n1", t0 + Duration::from_secs(1)),
            ResolveAction::DirectCache {
                endpoint: "tcp://1.1.1.1:7".into()
            }
        );
    }

    // F7：invalidate_push（Directory 变更 → Invalid → 下次重新 RESOLVE）
    #[test]
    fn invalidate_push() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("parrot://eu-1/user/svc", vec!["tcp://x:1".into()], 3, t0);
        assert!(matches!(
            resolve_decision(&mut c, "parrot://eu-1/user/svc", t0),
            ResolveAction::DirectCache { .. }
        ));
        c.invalidate("parrot://eu-1/user/svc");
        assert_eq!(
            resolve_decision(&mut c, "parrot://eu-1/user/svc", t0),
            ResolveAction::Resolve {
                key: "parrot://eu-1/user/svc".into()
            }
        );
        // 新版本回写恢复 Fresh
        c.put("parrot://eu-1/user/svc", vec!["tcp://y:2".into()], 4, t0);
        assert!(matches!(
            resolve_decision(&mut c, "parrot://eu-1/user/svc", t0),
            ResolveAction::DirectCache { endpoint } if endpoint == "tcp://y:2"
        ));
    }

    #[test]
    fn older_invalidation_cannot_erase_newer_version() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("service", vec!["tcp://x:1".into()], 9, t0);
        c.invalidate_versioned("service", 8);
        assert!(matches!(
            resolve_decision(&mut c, "service", t0),
            ResolveAction::DirectCache { .. }
        ));
        c.invalidate_versioned("service", 9);
        assert!(matches!(
            resolve_decision(&mut c, "service", t0),
            ResolveAction::Resolve { .. }
        ));
    }

    #[test]
    fn older_resolve_response_cannot_replace_newer_entry() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("service", vec!["tcp://new:1".into()], 9, t0);
        c.put("service", vec!["tcp://old:1".into()], 8, t0);
        assert!(matches!(
            resolve_decision(&mut c, "service", t0),
            ResolveAction::DirectCache { endpoint } if endpoint == "tcp://new:1"
        ));
    }

    // F7：directory_down_stale_service（目录全灭 → Stale 续服务 300s）
    #[test]
    fn directory_down_stale_service() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("parrot://n1", vec!["tcp://1.1.1.1:7".into()], 1, t0);
        // 目录挂了（无法 RESOLVE）——Stale 期决策仍是"试直连"
        let at = t0 + Duration::from_secs(200);
        assert_eq!(
            resolve_decision(&mut c, "parrot://n1", at),
            ResolveAction::TryDirectElseResolve {
                endpoint: "tcp://1.1.1.1:7".into()
            }
        );
    }

    // F7：前缀级联失效
    #[test]
    fn prefix_invalidate_cascade() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("parrot://eu-1/a", vec!["x".into()], 1, t0);
        c.put("parrot://eu-1/b", vec!["y".into()], 1, t0);
        c.put("parrot://us-1/c", vec!["z".into()], 1, t0);
        assert_eq!(c.invalidate_prefix("parrot://eu-1/"), 2);
        assert!(matches!(
            resolve_decision(&mut c, "parrot://eu-1/a", t0),
            ResolveAction::Resolve { .. }
        ));
        assert!(matches!(
            resolve_decision(&mut c, "parrot://us-1/c", t0),
            ResolveAction::DirectCache { .. }
        ));
    }

    // F7：空端点 → 中继降级
    #[test]
    fn empty_endpoints_relay_fallback() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("parrot://dead", vec![], 1, t0);
        assert_eq!(
            resolve_decision(&mut c, "parrot://dead", t0),
            ResolveAction::RelayFallback {
                key: "parrot://dead".into()
            }
        );
    }

    // ===== S2（DEV_06 §2）：缓存工作集 =====

    /// S2-6 容量上限 + LRU 淘汰：溢出时最久未用者先走
    #[test]
    fn s2_lru_eviction() {
        let mut c = ResolveCache::with_capacity(3);
        let t0 = Instant::now();
        c.put("k1", vec!["a".into()], 1, t0);
        c.put("k2", vec!["b".into()], 1, t0);
        c.put("k3", vec!["c".into()], 1, t0);
        // touch k1（变最新）
        c.get("k1", t0);
        // 溢出：k2 成最久未用 → 被淘汰
        c.put("k4", vec!["d".into()], 1, t0);
        assert_eq!(c.len(), 3);
        assert!(c.get("k2", t0).is_none(), "k2 应被 LRU 淘汰");
        assert!(c.get("k1", t0).is_some(), "k1 被 touch 保留");
        assert!(c.get("k4", t0).is_some());
    }

    /// S2-7 Invalid 优先淘汰（失效者先走——保留有效工作集）
    #[test]
    fn s2_invalid_evicted_first() {
        let mut c = ResolveCache::with_capacity(2);
        let t0 = Instant::now();
        c.put("fresh_a", vec!["a".into()], 1, t0);
        c.put("fresh_b", vec!["b".into()], 1, t0);
        // fresh_a 更老，但 fresh_b 被显式失效
        c.get("fresh_a", t0); // touch a → b 变最久未用
        c.invalidate("fresh_b");
        c.put("new_c", vec!["c".into()], 1, t0);
        // Invalid 的 fresh_b 先被淘汰，fresh_a 保留
        assert!(c.get("fresh_a", t0).is_some());
        assert!(c.get("new_c", t0).is_some());
        assert_eq!(c.len(), 2);
    }

    /// S2-8 命中率观测：stats 门禁（≥90%）基件
    #[test]
    fn s2_hit_ratio_stats() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        // 9 次命中
        c.put("k", vec!["a".into()], 1, t0);
        for _ in 0..9 {
            assert!(c.get("k", t0).is_some());
        }
        // 1 次穿透（miss）
        assert!(c.get("absent", t0).is_none());
        let s = c.stats();
        assert_eq!(s.hits, 9);
        assert_eq!(s.misses, 1);
        assert_eq!(s.hit_ratio_permille, 900);
        assert!((s.hit_ratio_percent() - 90.0).abs() < 1e-9);
    }

    /// S2-9 默认容量 65536（07 §14.4 工作集上限）
    #[test]
    fn s2_default_capacity() {
        let c = ResolveCache::new();
        assert_eq!(c.capacity, 65_536);
    }

    #[test]
    fn directory_identity_index_tracks_replacement_eviction_and_byte_pressure() {
        let now = Instant::now();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let first = FrameSender::new(tx, "one");
        let (tx, _rx2) = tokio::sync::mpsc::channel(1);
        let second = FrameSender::new(tx, "two");
        let install = |cache: &mut ResolveCache, key, peer: &FrameSender| {
            cache.put_mapping(
                key,
                vec!["mem://worker".into()],
                1,
                Duration::from_secs(1),
                now,
                Some(Box::new(DirectorySource {
                    node: "worker".into(),
                    issuer: peer.clone(),
                })),
            );
        };
        let mut c = ResolveCache::with_capacity(2);
        install(&mut c, "one:worker", &first);
        install(&mut c, "two:worker", &second);
        assert!(c.matches_connection("one:worker", &first));
        assert!(!c.matches_connection("one:worker", &second));
        c.put("other", vec![], 1, now);
        assert!(c
            .directory_for("worker", now)
            .unwrap()
            .same_connection(&second));
        assert!(c
            .directory_for("worker", now + Duration::from_secs(301))
            .is_none());
        c.invalidate_versioned("two:worker", 2);
        assert!(c.directories.is_empty());
        let mut limited =
            ResolveCache::with_limits(8, std::mem::size_of::<Record>() + "one:worker".len());
        install(&mut limited, "one:worker", &first);
        assert!(limited.directories.is_empty());
        assert_eq!(limited.version_floor("one:worker"), 1);
    }

    #[test]
    fn byte_budget_counts_reserved_storage_and_releases_it_on_replacement() {
        let mut endpoints = Vec::with_capacity(5);
        let mut endpoint = String::with_capacity(100);
        endpoint.push('a');
        endpoints.push(endpoint);
        let base = std::mem::size_of::<Record>() + 1;
        let limit =
            base + endpoints.capacity() * std::mem::size_of::<String>() + endpoints[0].capacity();
        let mut c = ResolveCache::with_limits(10, limit);
        let now = Instant::now();
        c.put("a", endpoints, 1, now);
        assert_eq!(c.retained_bytes(), limit);
        assert!(c.get("a", now).is_some());
        c.put("a", vec!["x".repeat(limit)], 2, now);
        assert_eq!(c.retained_bytes(), base);
        assert!(c.is_empty());
        c.put("a", vec![], 1, now);
        assert!(c.get("a", now).is_none());
        c.put("a", vec![], 2, now);
        assert!(c.get("a", now).is_some());
        c.invalidate_versioned("a", 3);
        assert_eq!(c.retained_bytes(), base);
        assert!(c.get("a", now).is_none());
        let mut tiny = ResolveCache::with_limits(10, base - 1);
        tiny.invalidate_versioned("a", 9);
        assert_eq!(tiny.retained_bytes(), 0);
    }

    #[test]
    fn byte_pressure_evicts_invalid_then_least_recent_values_until_the_result_fits() {
        let base = std::mem::size_of::<Record>() + 1;
        let mut c = ResolveCache::with_limits(10, 4 * base);
        let now = Instant::now();
        for key in ["a", "b", "c"] {
            c.put(key, vec![], 1, now);
        }
        c.invalidate_versioned("d", 11);
        c.get("a", now).unwrap();
        c.put("e", vec!["x".repeat(base)], 1, now);
        assert_eq!(c.version_floor("d"), 0);
        assert!(c.get("b", now).is_none());
        assert!(c.get("c", now).is_none());
        assert!(c.get("a", now).is_some());
        assert!(c.get("e", now).is_some());
        assert!(c.retained_bytes() <= 4 * base);
        assert_eq!(c.len(), 2);
    }

    // ===== S2 深度回归（真实语义审计补充） =====

    /// S2-REG-1：容量 1 的极限压测——每次 put 都触发淘汰，get 仍可命中刚写入项
    #[test]
    fn s2_reg_capacity_one() {
        let mut c = ResolveCache::with_capacity(1);
        let t0 = Instant::now();
        c.put("k1", vec!["a".into()], 1, t0);
        assert!(c.get("k1", t0).is_some());
        c.put("k2", vec!["b".into()], 1, t0);
        assert_eq!(c.len(), 1, "容量 1：k1 被淘汰");
        assert!(c.get("k1", t0).is_none());
        assert!(c.get("k2", t0).is_some());
    }

    /// S2-REG-2：invalidate_prefix 不放大淘汰——失效标记后容量淘汰优先清走
    #[test]
    fn s2_reg_prefix_invalidate_then_evict() {
        let mut c = ResolveCache::with_capacity(4);
        let t0 = Instant::now();
        for i in 0..4 {
            c.put(format!("parrot://eu/{i}"), vec!["a".into()], 1, t0);
        }
        // 全部失效（前缀级联）
        assert_eq!(c.invalidate_prefix("parrot://eu/"), 4);
        assert_eq!(c.len(), 4, "失效是标记不是删除");
        // 溢出写入：Invalid 4 条应先于 Fresh 被清
        c.put("new", vec!["n".into()], 1, t0);
        assert!(c.len() <= 4);
        // 失效条目已腾位——new 可查且不误伤
        assert!(c.get("new", t0).is_some());
    }

    /// S2-REG-3：stats 计数不受 put 影响（只有 get 计命中/穿透）
    #[test]
    fn s2_reg_stats_only_count_gets() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("k", vec!["a".into()], 1, t0);
        let s = c.stats();
        assert_eq!((s.hits, s.misses), (0, 0), "put 不计数");
        let _ = c.get("k", t0);
        let _ = c.get("absent", t0);
        let s = c.stats();
        assert_eq!((s.hits, s.misses), (1, 1));
    }

    /// S2-REG-4：Stale 命中计 hit（可用续服务——07 §9 降级语义）
    #[test]
    fn s2_reg_stale_counts_as_hit() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("k", vec!["a".into()], 1, t0);
        let at = t0 + Duration::from_secs(120); // Stale 窗口
        assert!(c.get("k", at).is_some());
        let s = c.stats();
        assert_eq!(s.hits, 1, "Stale 续服务是命中不是穿透");
    }

    /// S2-REG-5：失效条目 get 计 miss（Invalid = 穿透——必须重新 RESOLVE）
    #[test]
    fn s2_reg_invalid_counts_as_miss() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("k", vec!["a".into()], 1, t0);
        c.invalidate("k");
        assert!(c.get("k", t0).is_none());
        let s = c.stats();
        assert_eq!(s.misses, 1, "Invalid 视为穿透");
    }

    #[test]
    fn invalidation_floor_blocks_late_response_after_cache_miss() {
        let mut c = ResolveCache::with_capacity(2);
        let t0 = Instant::now();
        c.invalidate_versioned("gone", 9);
        c.put("gone", vec!["old".into()], 8, t0);
        assert!(c.get("gone", t0).is_none());
        c.put("gone", vec!["new".into()], 10, t0);
        assert_eq!(c.get("gone", t0).unwrap().0, &["new".to_owned()]);
    }

    #[test]
    fn invalidation_floor_blocks_late_response_over_existing_entry() {
        let mut c = ResolveCache::new();
        let t0 = Instant::now();
        c.put("node", vec!["v1".into()], 1, t0);
        c.invalidate_versioned("node", 2);
        // A response already in flight from version 1 must not resurrect the
        // invalidated route merely because the old entry still exists.
        c.put("node", vec!["stale".into()], 1, t0);
        assert!(c.get("node", t0).is_none());
        c.put("node", vec!["v3".into()], 3, t0);
        assert_eq!(c.get("node", t0).unwrap().0, &["v3".to_owned()]);
    }

    #[test]
    fn zero_ttl_retires_previous_value_and_equal_revision_can_be_revalidated() {
        let mut c = ResolveCache::new();
        let now = Instant::now();
        c.put("node", vec!["old".into()], 1, now);
        c.put_with_ttl("node", vec!["uncached".into()], 2, Duration::ZERO, now);
        assert!(c.get("node", now).is_none());
        c.put("node", vec!["obsolete".into()], 1, now);
        assert!(c.get("node", now).is_none());
        c.put("node", vec!["fresh-read".into()], 2, now);
        assert_eq!(c.get("node", now).unwrap().0, &["fresh-read".to_owned()]);
    }

    #[test]
    fn saturated_counters_preserve_exact_ratio_without_overflow() {
        let c = ResolveCache {
            hits: u64::MAX,
            misses: u64::MAX,
            ..Default::default()
        };
        assert_eq!(c.stats().hit_ratio_permille, 500);
        assert_eq!(c.stats().hit_ratio_percent(), 50.0);
    }
}
