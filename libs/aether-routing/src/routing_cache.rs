//! Application-layer routing cache
//!
//! Provides in-memory caching of routing tables for high-performance lookups.
//! This is a pure data structure without external dependencies.
//!
//! ## Structured Route Targets
//!
//! All route targets are stored as structured types, eliminating runtime string parsing:
//! - `C2MTarget`: Channel → Instance (measurement point)
//! - `C2CTarget`: Channel → Channel (data forwarding)
//! - `M2CTarget`: Instance → Channel (action/control)
//!
//! ## Single Index Design
//!
//! All routing tables use structured tuple keys for zero-allocation lookups:
//! - C2M/C2C: `(channel_id, point_type, point_id)`
//! - M2C: `(instance_id, point_type, point_id)`

use aether_domain::PointKind;
use arc_swap::ArcSwap;
use rustc_hash::FxHashMap;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

// ============================================================================
// Route Target Types
// ============================================================================

/// C2M (Channel to Model) route target
///
/// Routes channel point data to an instance measurement point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct C2MTarget {
    /// Target instance ID
    pub instance_id: u32,
    /// Target measurement point ID
    pub point_id: u32,
}

impl fmt::Display for C2MTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:M:{}", self.instance_id, self.point_id)
    }
}

/// C2C (Channel to Channel) route target
///
/// Routes channel point data to another channel point (data forwarding),
/// optionally with a linear transform: `target_value = scale * source + offset`.
/// `scale=1.0, offset=0.0` is the identity (no transform).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct C2CTarget {
    /// Target channel ID
    pub channel_id: u32,
    /// Target point kind (T/S/C/A on the persistence boundary)
    pub point_kind: PointKind,
    /// Target point ID
    pub point_id: u32,
    /// Linear scale factor (default 1.0)
    pub scale: f64,
    /// Linear offset (default 0.0)
    pub offset: f64,
}

impl C2CTarget {
    /// Apply the linear transform to a source value.
    #[inline]
    pub fn transform(&self, value: f64) -> f64 {
        self.scale * value + self.offset
    }
}

impl fmt::Display for C2CTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            self.channel_id,
            point_kind_code(self.point_kind),
            self.point_id
        )
    }
}

/// M2C (Model to Channel) route target
///
/// Routes instance action point to a channel point for control/adjustment.
/// This is a Copy type - clone is zero-cost (12 bytes stack copy).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct M2CTarget {
    /// Target channel ID
    pub channel_id: u32,
    /// Target point kind (typically command or action)
    pub point_kind: PointKind,
    /// Target point ID
    pub point_id: u32,
}

impl fmt::Display for M2CTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            self.channel_id,
            point_kind_code(self.point_kind),
            self.point_id
        )
    }
}

// ============================================================================
// Parsing helpers
// ============================================================================

/// Parse a three-part route without allocating a temporary vector.
fn route_parts(s: &str) -> Option<(u32, &str, u32)> {
    let (id, rest) = s.split_once(':')?;
    let (kind, point) = rest.split_once(':')?;
    Some((id.parse().ok()?, kind, point.parse().ok()?))
}

fn parse_c2m_target(s: &str) -> Option<C2MTarget> {
    // Preserve the legacy instance marker behavior.
    let (instance_id, _, point_id) = route_parts(s)?;
    Some(C2MTarget {
        instance_id,
        point_id,
    })
}

fn parse_channel_point(s: &str) -> Option<StructuredRouteKey> {
    let (id, kind, point) = route_parts(s)?;
    Some((id, parse_point_type(kind)?, point))
}

/// Parse a C2C value string. Accepts `"ch:type:point"` (identity transform)
/// or `"ch:type:point|scale|offset"` for a linear transform.
fn parse_c2c_value(s: &str) -> Option<C2CTarget> {
    let mut parts = s.splitn(3, '|');
    let target_str = parts.next()?;
    let (channel_id, point_kind, point_id) = parse_channel_point(target_str)?;
    let scale = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1.0);
    let offset = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    Some(C2CTarget {
        channel_id,
        point_kind,
        point_id,
        scale,
        offset,
    })
}

#[inline]
fn m2c_from_parts((channel_id, point_kind, point_id): (u32, PointKind, u32)) -> M2CTarget {
    M2CTarget {
        channel_id,
        point_kind,
        point_id,
    }
}

/// Parses the stable T/S/C/A representation at the SQLite compatibility boundary.
#[inline]
fn parse_point_type(value: &str) -> Option<PointKind> {
    match value {
        "T" => Some(PointKind::Telemetry),
        "S" => Some(PointKind::Status),
        "C" => Some(PointKind::Command),
        "A" => Some(PointKind::Action),
        // "M" is an instance Measurement marker, not a physical point kind.
        _ => None,
    }
}

#[inline]
const fn point_kind_code(kind: PointKind) -> &'static str {
    match kind {
        PointKind::Telemetry => "T",
        PointKind::Status => "S",
        PointKind::Command => "C",
        PointKind::Action => "A",
    }
}

#[inline]
const fn point_kind_order(kind: PointKind) -> u8 {
    match kind {
        PointKind::Telemetry => 0,
        PointKind::Status => 1,
        PointKind::Command => 2,
        PointKind::Action => 3,
    }
}

/// Structured route key type for C2M and C2C (zero-allocation lookups)
/// Format: (channel_id, point_type, point_id)
pub type StructuredRouteKey = (u32, PointKind, u32);

/// Structured route key type for M2C (zero-allocation lookups)
/// Format: (instance_id, point_type, point_id)
pub type StructuredM2CKey = (u32, PointKind, u32);

/// Reverse C2M lookup from an instance point to the physical source.
pub type StructuredC2MReverseKey = (u32, u32);
pub type StructuredC2MReverseTarget = StructuredRouteKey;

#[derive(Debug, Default)]
struct BuiltTables {
    c2m: FxHashMap<StructuredRouteKey, C2MTarget>,
    m2c: FxHashMap<StructuredM2CKey, M2CTarget>,
    c2c: FxHashMap<StructuredRouteKey, C2CTarget>,
    c2m_reverse: FxHashMap<StructuredC2MReverseKey, StructuredC2MReverseTarget>,
}

fn build_tables(
    c2m_data: HashMap<String, String>,
    m2c_data: HashMap<String, String>,
    c2c_data: HashMap<String, String>,
) -> BuiltTables {
    let mut tables = BuiltTables::default();
    for (k, v) in c2m_data {
        if let (Some(key), Some(target)) = (parse_channel_point(&k), parse_c2m_target(&v)) {
            tables.c2m.insert(key, target);
            // Keep the last source encountered for each instance point.
            tables
                .c2m_reverse
                .insert((target.instance_id, target.point_id), key);
        }
    }
    for (k, v) in m2c_data {
        if let (Some(key), Some(parts)) = (parse_channel_point(&k), parse_channel_point(&v)) {
            tables.m2c.insert(key, m2c_from_parts(parts));
        }
    }
    for (k, v) in c2c_data {
        if let (Some(key), Some(target)) = (parse_channel_point(&k), parse_c2c_value(&v)) {
            tables.c2c.insert(key, target);
        }
    }
    tables
}

/// Routing indexes published as a single snapshot. Each lookup, hash or
/// statistics call sees one version, even during a concurrent reload.
#[derive(Debug, Default)]
pub struct RoutingCache {
    tables: ArcSwap<BuiltTables>,
}

impl RoutingCache {
    /// Create an empty routing cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct routing cache from raw HashMap data
    ///
    /// Parses string targets into structured types at load time.
    /// Invalid targets are silently skipped (logged in production).
    ///
    /// ## Example
    /// ```rust
    /// use aether_routing::RoutingCache;
    /// use std::collections::HashMap;
    ///
    /// let c2m_data: HashMap<String, String> = HashMap::new(); // load from SQLite
    /// let m2c_data: HashMap<String, String> = HashMap::new(); // load from SQLite
    /// let c2c_data: HashMap<String, String> = HashMap::new(); // load from SQLite
    /// let cache = RoutingCache::from_maps(c2m_data, m2c_data, c2c_data);
    /// ```
    pub fn from_maps(
        c2m_data: HashMap<String, String>,
        m2c_data: HashMap<String, String>,
        c2c_data: HashMap<String, String>,
    ) -> Self {
        Self {
            tables: ArcSwap::from_pointee(build_tables(c2m_data, m2c_data, c2c_data)),
        }
    }

    /// Replace all routes and the reverse index in one atomic swap.
    pub fn update(
        &self,
        c2m_data: HashMap<String, String>,
        m2c_data: HashMap<String, String>,
        c2c_data: HashMap<String, String>,
    ) {
        self.tables
            .store(Arc::new(build_tables(c2m_data, m2c_data, c2c_data)));
    }

    /// Lookup C2M routing by string key (parses key first)
    ///
    /// For hot paths, prefer `lookup_c2m_by_parts()` to avoid string parsing.
    ///
    /// ## Example
    /// ```rust
    /// use aether_routing::RoutingCache;
    /// use std::collections::HashMap;
    ///
    /// let mut c2m = HashMap::new();
    /// c2m.insert("2:T:1".to_string(), "23:M:1".to_string());
    /// let cache = RoutingCache::from_maps(c2m, HashMap::new(), HashMap::new());
    ///
    /// if let Some(target) = cache.lookup_c2m("2:T:1") {
    ///     assert_eq!(target.instance_id, 23);
    ///     assert_eq!(target.point_id, 1);
    /// }
    /// ```
    pub fn lookup_c2m(&self, key: &str) -> Option<C2MTarget> {
        let (id, kind, point) = parse_channel_point(key)?;
        self.lookup_c2m_by_parts(id, kind, point)
    }

    /// Lookup C2M routing by structured key (zero-allocation)
    ///
    /// Use this method in hot paths to avoid string parsing overhead.
    ///
    /// ## Example
    /// ```rust
    /// use aether_domain::PointKind;
    /// use aether_routing::RoutingCache;
    /// use std::collections::HashMap;
    ///
    /// let mut c2m = HashMap::new();
    /// c2m.insert("2:T:1".to_string(), "23:M:1".to_string());
    /// let cache = RoutingCache::from_maps(c2m, HashMap::new(), HashMap::new());
    ///
    /// // Zero-allocation lookup
    /// if let Some(target) = cache.lookup_c2m_by_parts(2, PointKind::Telemetry, 1) {
    ///     assert_eq!(target.instance_id, 23);
    ///     assert_eq!(target.point_id, 1);
    /// }
    /// ```
    #[inline]
    pub fn lookup_c2m_by_parts(
        &self,
        channel_id: u32,
        point_kind: PointKind,
        point_id: u32,
    ) -> Option<C2MTarget> {
        self.tables
            .load()
            .c2m
            .get(&(channel_id, point_kind, point_id))
            .copied()
    }

    /// Reverse C2M lookup: instance/point → channel/point/type.
    ///
    /// O(1) hash lookup. Use this when you have an `(instance_id, point_id)`
    /// from a rule subscription or measurement reference and need to find the
    /// io-side channel that writes it.
    ///
    /// Returns `None` when the instance point has no C2M route configured.
    #[inline]
    pub fn lookup_c2m_reverse(
        &self,
        instance_id: u32,
        instance_point_id: u32,
    ) -> Option<(u32, PointKind, u32)> {
        self.tables
            .load()
            .c2m_reverse
            .get(&(instance_id, instance_point_id))
            .copied()
    }

    /// Lookup M2C routing by string key (parses key first)
    ///
    /// ## Example
    /// ```rust
    /// use aether_domain::PointKind;
    /// use aether_routing::RoutingCache;
    /// use std::collections::HashMap;
    ///
    /// let mut m2c = HashMap::new();
    /// m2c.insert("23:A:4".to_string(), "2:A:1".to_string());
    /// let cache = RoutingCache::from_maps(HashMap::new(), m2c, HashMap::new());
    ///
    /// if let Some(target) = cache.lookup_m2c("23:A:4") {
    ///     assert_eq!(target.channel_id, 2);
    ///     assert_eq!(target.point_kind, PointKind::Action);
    ///     assert_eq!(target.point_id, 1);
    /// }
    /// ```
    pub fn lookup_m2c(&self, key: &str) -> Option<M2CTarget> {
        let (id, kind, point) = parse_channel_point(key)?;
        self.lookup_m2c_by_parts(id, kind, point)
    }

    /// Lookup M2C routing by structured key (zero-allocation)
    #[inline]
    pub fn lookup_m2c_by_parts(
        &self,
        instance_id: u32,
        point_kind: PointKind,
        point_id: u32,
    ) -> Option<M2CTarget> {
        self.tables
            .load()
            .m2c
            .get(&(instance_id, point_kind, point_id))
            .copied()
    }

    /// Lookup C2C routing by structured key (zero-allocation)
    ///
    /// Use this method in hot paths to avoid string parsing overhead.
    ///
    /// ## Example
    /// ```rust
    /// use aether_domain::PointKind;
    /// use aether_routing::RoutingCache;
    /// use std::collections::HashMap;
    ///
    /// let mut c2c = HashMap::new();
    /// c2c.insert("1001:T:1".to_string(), "1002:T:5".to_string());
    /// let cache = RoutingCache::from_maps(HashMap::new(), HashMap::new(), c2c);
    ///
    /// // Zero-allocation lookup
    /// if let Some(target) = cache.lookup_c2c_by_parts(1001, PointKind::Telemetry, 1) {
    ///     assert_eq!(target.channel_id, 1002);
    ///     assert_eq!(target.point_id, 5);
    /// }
    /// ```
    #[inline]
    pub fn lookup_c2c_by_parts(
        &self,
        channel_id: u32,
        point_kind: PointKind,
        point_id: u32,
    ) -> Option<C2CTarget> {
        self.tables
            .load()
            .c2c
            .get(&(channel_id, point_kind, point_id))
            .copied()
    }

    /// Get cache statistics
    pub fn stats(&self) -> RoutingCacheStats {
        let tables = self.tables.load();
        RoutingCacheStats {
            c2m_count: tables.c2m.len(),
            m2c_count: tables.m2c.len(),
            c2c_count: tables.c2c.len(),
        }
    }

    /// Iterate over all C2M routes for IO-local routing projections.
    ///
    /// The returned Vec is a snapshot of the current routing state. Service
    /// readers and PointWatch rebuilds consume their typed, generation-pinned
    /// logical topology instead of this independently mutable cache.
    ///
    /// # Example
    /// ```ignore
    /// for (key, target) in routing_cache.c2m_iter() {
    ///     // key = (channel_id, point_type, point_id)
    ///     // target = C2MTarget { instance_id, point_id }
    /// }
    /// ```
    #[inline]
    pub fn c2m_iter(&self) -> Vec<(StructuredRouteKey, C2MTarget)> {
        let snapshot = self.tables.load();
        snapshot.c2m.iter().map(|(&k, &v)| (k, v)).collect()
    }

    /// Iterate over all M2C routes (for building reverse mappings)
    ///
    /// Returns a Vec of all M2C routes.
    #[inline]
    pub fn m2c_iter(&self) -> Vec<(StructuredM2CKey, M2CTarget)> {
        let snapshot = self.tables.load();
        snapshot.m2c.iter().map(|(&k, &v)| (k, v)).collect()
    }

    /// Hash sorted C2M and M2C routes from the same version, independent
    /// of insertion order and C2C forwarding configuration.
    pub fn content_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let tables = self.tables.load();
        let mut hasher = rustc_hash::FxHasher::default();

        let mut c2m_entries: Vec<_> = tables.c2m.iter().map(|(k, v)| (*k, *v)).collect();
        c2m_entries
            .sort_by_key(|((ch_id, kind, pt_id), _)| (*ch_id, point_kind_order(*kind), *pt_id));
        for ((ch_id, kind, pt_id), target) in c2m_entries {
            ch_id.hash(&mut hasher);
            point_kind_order(kind).hash(&mut hasher);
            pt_id.hash(&mut hasher);
            target.instance_id.hash(&mut hasher);
            target.point_id.hash(&mut hasher);
        }

        let mut m2c_entries: Vec<_> = tables.m2c.iter().map(|(k, v)| (*k, *v)).collect();
        m2c_entries
            .sort_by_key(|((inst_id, kind, pt_id), _)| (*inst_id, point_kind_order(*kind), *pt_id));
        for ((inst_id, kind, pt_id), target) in m2c_entries {
            inst_id.hash(&mut hasher);
            point_kind_order(kind).hash(&mut hasher);
            pt_id.hash(&mut hasher);
            target.channel_id.hash(&mut hasher);
            point_kind_order(target.point_kind).hash(&mut hasher);
            target.point_id.hash(&mut hasher);
        }

        // C2C omitted: it does not affect slot allocation or SHM layout identity.

        hasher.finish()
    }
}

/// Routing cache statistics
#[derive(Debug, Clone)]
pub struct RoutingCacheStats {
    pub c2m_count: usize,
    pub m2c_count: usize,
    pub c2c_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    fn routes(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|&(key, value)| (key.into(), value.into()))
            .collect()
    }

    #[test]
    fn test_routing_cache_creation() {
        let cache = RoutingCache::new();
        let stats = cache.stats();
        assert_eq!(stats.c2m_count, 0);
        assert_eq!(stats.m2c_count, 0);
    }

    #[test]
    fn test_from_maps() -> anyhow::Result<()> {
        let c2m_data = routes(&[("2:T:1", "23:M:1")]);

        let m2c_data = routes(&[("23:A:4", "2:A:1")]);

        let c2c_data = routes(&[("1001:T:1", "1002:T:5")]);

        let cache = RoutingCache::from_maps(c2m_data, m2c_data, c2c_data);

        // Verify C2M lookup returns structured type
        let c2m = cache
            .lookup_c2m("2:T:1")
            .context("expected configured route")?;
        assert_eq!(c2m.instance_id, 23);
        assert_eq!(c2m.point_id, 1);

        // Verify M2C lookup returns structured type
        let m2c = cache
            .lookup_m2c("23:A:4")
            .context("expected configured route")?;
        assert_eq!(m2c.channel_id, 2);
        assert_eq!(m2c.point_kind, PointKind::Action);
        assert_eq!(m2c.point_id, 1);

        // Verify C2C lookup returns structured type
        let c2c = cache
            .lookup_c2c_by_parts(1001, PointKind::Telemetry, 1)
            .context("expected configured route")?;
        assert_eq!(c2c.channel_id, 1002);
        assert_eq!(c2c.point_kind, PointKind::Telemetry);
        assert_eq!(c2c.point_id, 5);

        let stats = cache.stats();
        assert_eq!(stats.c2m_count, 1);
        assert_eq!(stats.m2c_count, 1);
        assert_eq!(stats.c2c_count, 1);
        Ok(())
    }

    #[test]
    fn test_by_parts_lookup() -> anyhow::Result<()> {
        let c2m_data = routes(&[("2:T:1", "23:M:1")]);

        let c2c_data = routes(&[("1001:T:1", "1002:T:5")]);

        let cache = RoutingCache::from_maps(c2m_data, HashMap::new(), c2c_data);

        // Test C2M by_parts lookup
        let c2m = cache
            .lookup_c2m_by_parts(2, PointKind::Telemetry, 1)
            .context("expected configured route")?;
        assert_eq!(c2m.instance_id, 23);
        assert_eq!(c2m.point_id, 1);

        // Test C2C by_parts lookup
        let c2c = cache
            .lookup_c2c_by_parts(1001, PointKind::Telemetry, 1)
            .context("expected configured route")?;
        assert_eq!(c2c.channel_id, 1002);
        assert_eq!(c2c.point_id, 5);

        // Non-existent should return None
        assert!(
            cache
                .lookup_c2m_by_parts(999, PointKind::Telemetry, 1)
                .is_none()
        );
        assert!(
            cache
                .lookup_c2c_by_parts(999, PointKind::Telemetry, 1)
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn test_update() -> anyhow::Result<()> {
        let cache = RoutingCache::new();

        let c2m_data = routes(&[("2:T:1", "23:M:1")]);

        let m2c_data = routes(&[("23:A:4", "2:A:1")]);

        let c2c_data = routes(&[("1001:S:2", "1002:S:3")]);

        cache.update(c2m_data, m2c_data, c2c_data);

        // Verify updated values
        let c2m = cache
            .lookup_c2m("2:T:1")
            .context("expected configured route")?;
        assert_eq!(c2m.instance_id, 23);
        assert_eq!(c2m.point_id, 1);

        let m2c = cache
            .lookup_m2c("23:A:4")
            .context("expected configured route")?;
        assert_eq!(m2c.channel_id, 2);
        assert_eq!(m2c.point_kind, PointKind::Action);
        assert_eq!(m2c.point_id, 1);

        let c2c = cache
            .lookup_c2c_by_parts(1001, PointKind::Status, 2)
            .context("expected configured route")?;
        assert_eq!(c2c.channel_id, 1002);
        assert_eq!(c2c.point_kind, PointKind::Status);
        assert_eq!(c2c.point_id, 3);
        Ok(())
    }

    #[test]
    fn test_parse_invalid_targets() {
        // Invalid format should be skipped
        let c2m_data = routes(&[
            ("valid:T:1", "23:M:1"),
            ("invalid:T:2", "not:a:valid:target"),
            ("also_invalid", "short"),
        ]);

        let cache = RoutingCache::from_maps(c2m_data, HashMap::new(), HashMap::new());

        // Even "valid" is not a numeric channel ID.
        assert_eq!(cache.stats().c2m_count, 0);
    }

    #[test]
    fn test_parse_valid_numeric_keys() {
        let c2m_data = routes(&[("100:T:1", "23:M:1"), ("100:T:2", "23:M:2")]);

        let cache = RoutingCache::from_maps(c2m_data, HashMap::new(), HashMap::new());

        assert!(cache.lookup_c2m("100:T:1").is_some());
        assert!(cache.lookup_c2m("100:T:2").is_some());
        assert_eq!(cache.stats().c2m_count, 2);
    }

    #[test]
    fn test_c2m_iter() {
        let c2m_data = routes(&[
            ("1001:T:1", "5:M:10"),
            ("1001:T:2", "5:M:20"),
            ("1002:S:1", "6:M:30"),
        ]);

        let m2c_data = routes(&[("5:A:1", "1001:C:1")]);

        let cache = RoutingCache::from_maps(c2m_data, m2c_data, HashMap::new());

        // Test c2m_iter
        let c2m_routes = cache.c2m_iter();
        assert_eq!(c2m_routes.len(), 3);

        // Verify routes contain expected data
        let has_route = c2m_routes.iter().any(|(key, target)| {
            key.0 == 1001 && key.1 == PointKind::Telemetry && key.2 == 1 && target.instance_id == 5
        });
        assert!(has_route);

        // Test m2c_iter
        let m2c_routes = cache.m2c_iter();
        assert_eq!(m2c_routes.len(), 1);

        let has_m2c_route = m2c_routes.iter().any(|(key, target)| {
            key.0 == 5 && key.1 == PointKind::Action && key.2 == 1 && target.channel_id == 1001
        });
        assert!(has_m2c_route);
    }

    // ========== Content Hash Tests ==========

    #[test]
    fn reload_never_mixes_versions_within_a_hash_or_stats_read() {
        let cache = RoutingCache::new();
        let empty = cache.content_hash();
        let populated = || routes(&[("2:T:1", "23:M:1")]);
        let commands = || routes(&[("23:A:4", "2:A:1")]);
        let full = RoutingCache::from_maps(populated(), commands(), HashMap::new()).content_hash();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..2_000 {
                    cache.update(populated(), commands(), HashMap::new());
                    cache.update(HashMap::new(), HashMap::new(), HashMap::new());
                }
            });
            start.wait();
            for _ in 0..10_000 {
                let stats = cache.stats();
                assert_eq!(stats.c2m_count, stats.m2c_count);
                let hash = cache.content_hash();
                assert!(hash == empty || hash == full, "mixed route versions");
            }
        });
    }

    #[test]
    fn test_content_hash_deterministic() {
        let c2m_data = routes(&[("1001:T:1", "5:M:10"), ("1001:T:2", "5:M:20")]);

        let m2c_data = routes(&[("5:A:1", "1001:C:1")]);

        // Create two caches with same data
        let cache1 = RoutingCache::from_maps(c2m_data.clone(), m2c_data.clone(), HashMap::new());
        let cache2 = RoutingCache::from_maps(c2m_data, m2c_data, HashMap::new());

        // Hash should be identical
        assert_eq!(cache1.content_hash(), cache2.content_hash());
    }

    #[test]
    fn test_content_hash_differs_on_data_change() {
        let c2m_data = routes(&[("1001:T:1", "5:M:10")]);

        let cache1 = RoutingCache::from_maps(c2m_data, HashMap::new(), HashMap::new());

        // Different data
        let c2m_data2 = routes(&[("1001:T:1", "6:M:10")]);

        let cache2 = RoutingCache::from_maps(c2m_data2, HashMap::new(), HashMap::new());

        // Hash should differ
        assert_ne!(cache1.content_hash(), cache2.content_hash());
    }

    #[test]
    fn test_content_hash_empty_cache() {
        let cache = RoutingCache::new();
        assert_eq!(cache.content_hash(), RoutingCache::default().content_hash());
    }

    #[test]
    fn test_content_hash_c2c_not_included() {
        let c2m_data = routes(&[("1001:T:1", "5:M:10")]);

        // Cache with C2C
        let c2c_data = routes(&[("1001:T:1", "1002:T:1")]);

        let cache1 = RoutingCache::from_maps(c2m_data.clone(), HashMap::new(), HashMap::new());
        let cache2 = RoutingCache::from_maps(c2m_data, HashMap::new(), c2c_data);

        // C2C should NOT affect hash (doesn't affect slot allocation)
        assert_eq!(cache1.content_hash(), cache2.content_hash());
    }
}
