//! Plug-in declared caching policies and named sub-cache pools.
//!
//! A plug-in may declare a [`PluginCacheConfig`] inside [`PluginManifest::cache`] describing:
//! - how the host render cache should treat the plug-in ([`PluginCacheMode`]), its bounded
//!   `temporal_radius` (in frames), and whether it reads its own parameter history;
//! - named intermediate cache pools ([`PluginCachePoolSpec`]) for expensive sub-products such as
//!   depth maps, mattes, alpha passes, optical flow fields, or neural embeddings.
//!
//! Pool storage is managed centrally by the host:
//! - memory accounting plugs into `effectcraft_render::memory::Accountant` via [`set_hooks`],
//!   [`bytes`], [`oldest`], [`drop_oldest`], and [`refills`];
//! - optional disk persistence (`persist: true`) plugs into `DiskCache` via [`PluginCacheStore`]
//!   and [`set_store`] (mirroring `crate::roto::SegStore`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};

use serde::{Deserialize, Serialize};

use crate::plugin::{PluginManifest, PluginParamKind, PluginParams};

/// Maximum number of named cache pools one plug-in manifest may declare.
pub const MAX_CACHE_POOLS: usize = 32;
/// Maximum byte size of a single cached plug-in pool entry (256 MiB).
pub const MAX_ENTRY_BYTES: usize = 256 << 20;
/// Maximum per-pool soft memory cap in MiB that a manifest may request.
pub const MAX_POOL_MB: u32 = 16_384;
/// Maximum bounded temporal radius (in frames) a manifest may declare.
pub const MAX_TEMPORAL_RADIUS: u32 = 600;
/// Assumed cost per MiB (µs) when a plug-in stores an entry with `cost_us == 0`.
pub const DEFAULT_US_PER_MB: u64 = 4_000;
/// Number of recently evicted keys remembered to detect cache thrashing (refills).
const EVICTED_KEPT: usize = 256;

fn default_true() -> bool {
    true
}

/// How the host render cache and dirty-range tracker should classify a plug-in effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCacheMode {
    /// Legacy behaviour inferred from `EffectPlugin::reads_other_times()` and `api` / ABI version.
    #[default]
    Auto,
    /// Pure function of the current frame's pixels and evaluated parameters (independent of time
    /// and other frames). Editing a keyframe in one segment keeps other segments cached.
    Stateless,
    /// Depends on the current layer time as well as the current frame and evaluated parameters,
    /// but does not read neighbouring frames.
    TimeDependent,
    /// Reads neighbouring frames (bounded when `temporalRadius` is set).
    Temporal,
    /// Never cache the layer buffer produced by this plug-in.
    Uncached,
}

/// Specification of one named intermediate cache pool declared by a plug-in manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginCachePoolSpec {
    /// Unique pool name within the plug-in (ASCII letters, digits, `_`, `.`, `-`, 1..=64 chars).
    pub name: String,
    /// Whether entries may persist in the host's on-disk cache across sessions.
    #[serde(default)]
    pub persist: bool,
    /// Optional soft memory cap for this pool in MiB (`0` = governed solely by the global budget).
    #[serde(default)]
    pub max_mb: u32,
    /// Declared parameter IDs that participate in [`derive_pool_key`]. Parameters not listed here
    /// can change freely without invalidating entries in this pool.
    #[serde(default)]
    pub params: Vec<String>,
    /// Whether input frame dimensions, scale, and pixels participate in [`derive_pool_key`].
    #[serde(default = "default_true")]
    pub depends_on_input: bool,
    /// Whether current layer time participates in [`derive_pool_key`].
    #[serde(default)]
    pub depends_on_time: bool,
    /// Whether entries are isolated per effect instance (`true`) or shared across instances of
    /// the same plug-in (`false`).
    #[serde(default = "default_true")]
    pub per_instance: bool,
}

/// Plug-in caching declarations embedded in [`PluginManifest::cache`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginCacheConfig {
    #[serde(default)]
    pub mode: PluginCacheMode,
    /// Maximum frames before/after the current frame read in [`PluginCacheMode::Temporal`] mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporal_radius: Option<u32>,
    /// Whether rendering reads its own parameters at times other than the current frame.
    #[serde(default)]
    pub reads_param_history: bool,
    /// Named intermediate cache pools managed by the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pools: Vec<PluginCachePoolSpec>,
}

impl PluginCacheConfig {
    /// Look up a declared pool spec by name.
    pub fn pool(&self, name: &str) -> Option<&PluginCachePoolSpec> {
        self.pools.iter().find(|p| p.name == name)
    }

    /// Validate cache configuration against the plug-in's declared parameter IDs.
    pub fn validate(&self, plugin_id: &str, declared_param_ids: &HashSet<&str>) -> Result<(), String> {
        if let Some(r) = self.temporal_radius
            && r > MAX_TEMPORAL_RADIUS
        {
            return Err(format!("plug-in `{plugin_id}`: cache temporalRadius {r} exceeds max {MAX_TEMPORAL_RADIUS}"));
        }
        if self.pools.len() > MAX_CACHE_POOLS {
            return Err(format!("plug-in `{plugin_id}`: declares {} cache pools (at most {MAX_CACHE_POOLS})", self.pools.len()));
        }
        let mut seen = HashSet::new();
        for pool in &self.pools {
            let ok_name =
                !pool.name.is_empty() && pool.name.len() <= 64 && pool.name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
            if !ok_name || !seen.insert(pool.name.as_str()) {
                return Err(format!("plug-in `{plugin_id}`: bad or duplicate cache pool name `{}`", pool.name));
            }
            if pool.max_mb > MAX_POOL_MB {
                return Err(format!("plug-in `{plugin_id}`: cache pool `{}` maxMb {} exceeds {MAX_POOL_MB}", pool.name, pool.max_mb));
            }
            for param in &pool.params {
                if !declared_param_ids.contains(param.as_str()) {
                    return Err(format!("plug-in `{plugin_id}`: cache pool `{}` references unknown parameter `{param}`", pool.name));
                }
            }
        }
        Ok(())
    }
}

/// Hit/miss and memory statistics for all plug-in cache pools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PluginCacheStats {
    pub entries: usize,
    pub bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub refills: u64,
}

/// Candidate entry exposed to the host's unified memory accountant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OldestEntry {
    pub used: u64,
    pub bytes: usize,
    pub cost_us: u64,
}

/// Second-level persistent store for pools with `persist: true` (implemented by `DiskCache`).
pub trait PluginCacheStore: Send + Sync {
    fn get_plugin_blob(&self, key: u128) -> Option<Vec<u8>>;
    fn put_plugin_blob(&self, key: u128, data: &[u8]);
}

/// Callbacks connecting the pool manager to the host's memory accountant.
#[derive(Clone, Copy)]
struct Hooks {
    tick: fn() -> u64,
    on_growth: fn(usize),
}

fn hooks_slot() -> &'static RwLock<Option<Hooks>> {
    static H: OnceLock<RwLock<Option<Hooks>>> = OnceLock::new();
    H.get_or_init(|| RwLock::new(None))
}

fn store_slot() -> &'static RwLock<Option<Weak<dyn PluginCacheStore>>> {
    static S: OnceLock<RwLock<Option<Weak<dyn PluginCacheStore>>>> = OnceLock::new();
    S.get_or_init(|| RwLock::new(None))
}

/// Install the memory accountant timestamp and growth notification hooks.
pub fn set_hooks(tick: fn() -> u64, on_growth: fn(usize)) {
    if let Ok(mut g) = hooks_slot().write() {
        *g = Some(Hooks { tick, on_growth });
    }
}

/// Attach (or clear) the optional persistent disk store (held weakly).
pub fn set_store(store: Option<Weak<dyn PluginCacheStore>>) {
    if let Ok(mut g) = store_slot().write() {
        *g = store;
    }
}

fn persistent_store() -> Option<Arc<dyn PluginCacheStore>> {
    store_slot().read().ok()?.as_ref()?.upgrade()
}

fn fallback_tick() -> u64 {
    static CLOCK: AtomicU64 = AtomicU64::new(1);
    CLOCK.fetch_add(1, Ordering::Relaxed)
}

fn now_tick() -> u64 {
    hooks_slot().read().ok().and_then(|g| g.map(|h| (h.tick)())).unwrap_or_else(fallback_tick)
}

fn notify_growth(bytes: usize) {
    if let Some(cb) = hooks_slot().read().ok().and_then(|g| g.map(|h| h.on_growth)) {
        cb(bytes);
    }
}

/// Default recompute cost estimate (µs) for an entry of `bytes` bytes.
fn default_cost_us(bytes: usize) -> u64 {
    let mb = u64::try_from(bytes).unwrap_or(u64::MAX) >> 20;
    mb.max(1).saturating_mul(DEFAULT_US_PER_MB)
}

/// Two-lane 64-bit FNV-1a streaming hasher producing a deterministic, cross-platform 128-bit key.
struct Hash128 {
    a: u64,
    b: u64,
}

impl Default for Hash128 {
    fn default() -> Self {
        Self { a: 0xcbf2_9ce4_8422_2325, b: 0x8422_2325_cbf2_9ce4 }
    }
}

impl Hash128 {
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.a ^= u64::from(byte);
            self.a = self.a.wrapping_mul(0x0100_0000_01b3);
            self.b ^= u64::from(byte).wrapping_add(0x9e);
            self.b = self.b.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_part(&mut self, bytes: &[u8]) {
        self.write_bytes(&(bytes.len() as u64).to_le_bytes());
        self.write_bytes(bytes);
    }

    fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u128(&mut self, v: u128) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn finish(self) -> u128 {
        (u128::from(self.a) << 64) | u128::from(self.b)
    }
}

/// Compute a deterministic 128-bit hash over length-delimited byte slices.
pub fn hash128(parts: &[&[u8]]) -> u128 {
    let mut h = Hash128::default();
    for p in parts {
        h.write_part(p);
    }
    h.finish()
}

/// Compute a deterministic 128-bit hash of RGBA `f32` pixels (`-0.0` canonicalised to `+0.0`).
pub fn hash_pixels_128(pixels: &[[f32; 4]]) -> u128 {
    let mut h = Hash128::default();
    h.write_part(b"ec-pixels-v1");
    h.write_u64(pixels.len() as u64);
    for px in pixels {
        for &c in px {
            let bits = if c == 0.0 { 0u32 } else { c.to_bits() };
            h.write_u32(bits);
        }
    }
    h.finish()
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 { 0 } else { v.to_bits() }
}

/// Derive a deterministic 16-byte cache key for `pool` from the subset of inputs declared in its
/// [`PluginCachePoolSpec`].
#[allow(clippy::too_many_arguments)]
pub fn derive_pool_key(
    manifest: &PluginManifest,
    pool: &PluginCachePoolSpec,
    width: u32,
    height: u32,
    scale: f64,
    input_hash: Option<u128>,
    time: f64,
    params: &PluginParams,
    extra: &[u8],
) -> [u8; 16] {
    let mut h = Hash128::default();
    h.write_part(b"ec-pool-key-v1");
    h.write_part(manifest.id.as_bytes());
    h.write_part(manifest.version.as_bytes());
    h.write_part(pool.name.as_bytes());
    if pool.depends_on_input {
        h.write_u32(width);
        h.write_u32(height);
        h.write_u64(canonical_f64_bits(scale));
        match input_hash {
            Some(ih) => {
                h.write_bytes(&[1]);
                h.write_u128(ih);
            }
            None => h.write_bytes(&[0]),
        }
    }
    if pool.depends_on_time {
        h.write_u64(canonical_f64_bits(time));
    }
    for param_id in &pool.params {
        h.write_part(param_id.as_bytes());
        let mut flat_at = 0usize;
        let mut text_at = 0usize;
        for p in &manifest.params {
            let w = p.kind.width();
            let is_text = matches!(
                p.kind,
                PluginParamKind::Text { .. } | PluginParamKind::Hidden { .. } | PluginParamKind::Curve { .. } | PluginParamKind::CustomUi { .. }
            );
            if p.id == *param_id {
                h.write_u64(w as u64);
                if let Some(slice) = params.flat.get(flat_at..flat_at + w) {
                    for &v in slice {
                        h.write_u64(canonical_f64_bits(v));
                    }
                }
                if is_text {
                    let s = params.texts.get(text_at).map(String::as_str).unwrap_or("");
                    h.write_part(s.as_bytes());
                } else {
                    h.write_u64(0);
                }
                break;
            }
            flat_at = flat_at.saturating_add(w);
            if is_text {
                text_at = text_at.saturating_add(1);
            }
        }
    }
    h.write_part(extra);
    h.finish().to_le_bytes()
}

/// Derive the host-scoped 128-bit storage key combining plug-in identity, pool name, optional
/// instance scope, and the caller's `user_key`.
pub fn composite_key(plugin_id: &str, plugin_version: &str, pool: &PluginCachePoolSpec, instance_key: u64, user_key: &[u8]) -> u128 {
    let mut h = Hash128::default();
    h.write_part(b"ec-plugin-cache-v1");
    h.write_part(plugin_id.as_bytes());
    h.write_part(plugin_version.as_bytes());
    h.write_part(pool.name.as_bytes());
    h.write_u64(if pool.per_instance { instance_key } else { 0 });
    h.write_part(user_key);
    h.finish()
}

struct Entry {
    data: Arc<[u8]>,
    bytes: usize,
    last_use: u64,
    used: u64,
    cost_us: u64,
    pool_key: (Arc<str>, Arc<str>),
    instance_key: u64,
}

#[derive(Default)]
struct Inner {
    map: HashMap<u128, Entry>,
    order: BTreeMap<u64, u128>,
    pool_bytes: HashMap<(Arc<str>, Arc<str>), usize>,
    bytes: usize,
    clock: u64,
    hits: u64,
    misses: u64,
    evicted: VecDeque<u128>,
    refills: u64,
}

impl Inner {
    fn touch(&mut self, key: u128, now: u64) {
        let Some(e) = self.map.get_mut(&key) else { return };
        self.order.remove(&e.last_use);
        e.last_use = now;
        e.used = now_tick();
        self.order.insert(now, key);
    }

    fn take(&mut self, key: u128) -> Option<Entry> {
        let e = self.map.remove(&key)?;
        self.order.remove(&e.last_use);
        self.bytes = self.bytes.saturating_sub(e.bytes);
        if let Some(pb) = self.pool_bytes.get_mut(&e.pool_key) {
            *pb = pb.saturating_sub(e.bytes);
            if *pb == 0 {
                self.pool_bytes.remove(&e.pool_key);
            }
        }
        Some(e)
    }

    fn evict(&mut self, key: u128) -> usize {
        let Some(e) = self.take(key) else { return 0 };
        if self.evicted.len() >= EVICTED_KEPT {
            self.evicted.pop_front();
        }
        self.evicted.push_back(key);
        e.bytes
    }

    fn insert_entry(&mut self, key: u128, data: Arc<[u8]>, cost_us: u64, pool_key: (Arc<str>, Arc<str>), instance_key: u64) {
        let bytes = data.len();
        if let Some(old) = self.take(key) {
            let _ = old;
        }
        self.clock = self.clock.saturating_add(1);
        let last_use = self.clock;
        let used = now_tick();
        let entry = Entry { data, bytes, last_use, used, cost_us, pool_key: pool_key.clone(), instance_key };
        self.order.insert(last_use, key);
        self.bytes = self.bytes.saturating_add(bytes);
        *self.pool_bytes.entry(pool_key).or_insert(0) += bytes;
        self.map.insert(key, entry);
    }

    fn evict_pool_to(&mut self, pool_key: &(Arc<str>, Arc<str>), cap: usize) {
        while self.pool_bytes.get(pool_key).copied().unwrap_or(0) > cap {
            let victim = self.order.values().copied().find(|k| self.map.get(k).is_some_and(|e| e.pool_key == *pool_key && Arc::strong_count(&e.data) == 1));
            let Some(k) = victim else { break };
            self.evict(k);
        }
    }

    fn oldest_free_key(&self) -> Option<u128> {
        self.order.values().copied().find(|k| self.map.get(k).is_some_and(|e| Arc::strong_count(&e.data) == 1))
    }
}

fn manager() -> &'static Mutex<Inner> {
    static M: OnceLock<Mutex<Inner>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(Inner::default()))
}

fn lock_inner() -> std::sync::MutexGuard<'static, Inner> {
    manager().lock().unwrap_or_else(PoisonError::into_inner)
}

/// Look up an entry in a declared plug-in cache pool. Checks RAM first, then the persistent disk
/// store when `pool.persist` is enabled (promoting hits into RAM).
pub fn get(manifest: &PluginManifest, pool_name: &str, instance_key: u64, user_key: &[u8]) -> Option<Arc<[u8]>> {
    let pool = manifest.cache.pool(pool_name)?;
    let full_key = composite_key(&manifest.id, &manifest.version, pool, instance_key, user_key);
    {
        let mut g = lock_inner();
        g.clock = g.clock.saturating_add(1);
        let now = g.clock;
        if let Some(data) = g.map.get(&full_key).map(|e| e.data.clone()) {
            g.touch(full_key, now);
            g.hits = g.hits.saturating_add(1);
            return Some(data);
        }
        g.misses = g.misses.saturating_add(1);
        if let Some(pos) = g.evicted.iter().position(|k| *k == full_key) {
            g.evicted.remove(pos);
            g.refills = g.refills.saturating_add(1);
        }
    }
    if !pool.persist {
        return None;
    }
    let disk_data = persistent_store()?.get_plugin_blob(full_key)?;
    if disk_data.len() > MAX_ENTRY_BYTES {
        return None;
    }
    let bytes = disk_data.len();
    let cap = if pool.max_mb > 0 { usize::try_from(u64::from(pool.max_mb) << 20).unwrap_or(usize::MAX) } else { usize::MAX };
    let data: Arc<[u8]> = disk_data.into();
    if bytes <= cap {
        let pool_key = (Arc::from(manifest.id.as_str()), Arc::from(pool.name.as_str()));
        {
            let mut g = lock_inner();
            if pool.max_mb > 0 {
                g.evict_pool_to(&pool_key, cap.saturating_sub(bytes));
            }
            g.insert_entry(full_key, data.clone(), default_cost_us(bytes), pool_key, if pool.per_instance { instance_key } else { 0 });
        }
        notify_growth(bytes);
    }
    Some(data)
}

/// Store an entry in a declared plug-in cache pool. Enforces [`MAX_ENTRY_BYTES`] and the pool's
/// optional `max_mb` soft cap, notifies the global memory accountant after releasing locks, and
/// queues disk persistence when `pool.persist` is enabled.
pub fn put(manifest: &PluginManifest, pool_name: &str, instance_key: u64, user_key: &[u8], data: Vec<u8>, cost_us: u64) -> bool {
    let Some(pool) = manifest.cache.pool(pool_name) else { return false };
    let bytes = data.len();
    if bytes > MAX_ENTRY_BYTES {
        return false;
    }
    let full_key = composite_key(&manifest.id, &manifest.version, pool, instance_key, user_key);
    let cap = if pool.max_mb > 0 { usize::try_from(u64::from(pool.max_mb) << 20).unwrap_or(usize::MAX) } else { usize::MAX };
    let cost = if cost_us > 0 { cost_us } else { default_cost_us(bytes) };
    let persist = pool.persist;
    let store = if persist { persistent_store() } else { None };
    let arc: Arc<[u8]> = data.into();
    let stored_in_ram = bytes <= cap;
    if stored_in_ram {
        let pool_key = (Arc::from(manifest.id.as_str()), Arc::from(pool.name.as_str()));
        {
            let mut g = lock_inner();
            if pool.max_mb > 0 {
                g.evict_pool_to(&pool_key, cap.saturating_sub(bytes));
            }
            g.insert_entry(full_key, arc.clone(), cost, pool_key, if pool.per_instance { instance_key } else { 0 });
        }
        notify_growth(bytes);
    }
    if let Some(s) = store {
        s.put_plugin_blob(full_key, &arc);
    }
    stored_in_ram || persist
}

/// Clear RAM entries belonging to a declared pool (`instance_key`-scoped when `per_instance`).
pub fn clear_pool(manifest: &PluginManifest, pool_name: &str, instance_key: u64) {
    let Some(pool) = manifest.cache.pool(pool_name) else { return };
    let pool_key = (Arc::from(manifest.id.as_str()), Arc::from(pool.name.as_str()));
    let scoped = pool.per_instance;
    let mut g = lock_inner();
    let keys: Vec<u128> = g.map.iter().filter(|(_, e)| e.pool_key == pool_key && (!scoped || e.instance_key == instance_key)).map(|(k, _)| *k).collect();
    for k in keys {
        g.take(k);
    }
}

/// Drop all RAM entries across all plug-in cache pools (called on Edit ▸ Purge / Reload Footage).
pub fn purge() {
    let mut g = lock_inner();
    g.map.clear();
    g.order.clear();
    g.pool_bytes.clear();
    g.bytes = 0;
    g.evicted.clear();
}

/// Total RAM bytes currently held by all plug-in cache pools.
pub fn bytes() -> usize {
    lock_inner().bytes
}

/// The least recently used unheld entry available for eviction by the memory accountant.
pub fn oldest() -> Option<OldestEntry> {
    let g = lock_inner();
    let k = g.oldest_free_key()?;
    let e = g.map.get(&k)?;
    Some(OldestEntry { used: e.used, bytes: e.bytes, cost_us: e.cost_us })
}

/// Drop the least recently used unheld entry; returns bytes freed (0 when nothing can be dropped).
pub fn drop_oldest() -> usize {
    let mut g = lock_inner();
    let Some(k) = g.oldest_free_key() else { return 0 };
    g.evict(k)
}

/// Total refill count (keys requested again shortly after eviction).
pub fn refills() -> u64 {
    lock_inner().refills
}

/// Current hit/miss/refill and memory statistics.
pub fn stats() -> PluginCacheStats {
    let g = lock_inner();
    PluginCacheStats { entries: g.map.len(), bytes: g.bytes, hits: g.hits, misses: g.misses, refills: g.refills }
}

/// Serialises tests that inspect global eviction or call [`purge`].
#[cfg(test)]
pub(crate) fn serial_test() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{PluginParam, PluginParamKind};

    fn test_manifest(id: &str, max_mb: u32, per_instance: bool, persist: bool) -> PluginManifest {
        PluginManifest {
            api: 2,
            id: id.into(),
            name: "Cache Test".into(),
            category: "Test Plug-ins".into(),
            version: "1.0".into(),
            author: String::new(),
            description: String::new(),
            overlay: false,
            margin: 0,
            cache: PluginCacheConfig {
                mode: PluginCacheMode::Stateless,
                temporal_radius: None,
                reads_param_history: false,
                pools: vec![PluginCachePoolSpec {
                    name: "depth".into(),
                    persist,
                    max_mb,
                    params: vec!["quality".into()],
                    depends_on_input: true,
                    depends_on_time: false,
                    per_instance,
                }],
            },
            params: vec![
                PluginParam {
                    id: "quality".into(),
                    name: "Quality".into(),
                    group: String::new(),
                    kind: PluginParamKind::Slider { default: 1.0, min: 0.0, max: 4.0, slider_min: None, slider_max: None, decimals: 0, integer: true },
                },
                PluginParam {
                    id: "grade".into(),
                    name: "Grade".into(),
                    group: String::new(),
                    kind: PluginParamKind::Slider { default: 0.0, min: -1.0, max: 1.0, slider_min: None, slider_max: None, decimals: 2, integer: false },
                },
            ],
        }
    }

    #[test]
    fn manifest_cache_validation_rejects_bad_pools_and_unknown_params() {
        let m = test_manifest("org.test.cache.valid", 16, true, false);
        assert!(m.validate().is_ok());

        let mut dup = m.clone();
        dup.cache.pools.push(dup.cache.pools[0].clone());
        assert!(dup.validate().unwrap_err().contains("duplicate"));

        let mut bad_name = m.clone();
        bad_name.cache.pools[0].name = "bad pool!".into();
        assert!(bad_name.validate().unwrap_err().contains("bad or duplicate"));

        let mut unknown = m.clone();
        unknown.cache.pools[0].params.push("missing".into());
        assert!(unknown.validate().unwrap_err().contains("unknown parameter"));

        let mut too_far = m.clone();
        too_far.cache.temporal_radius = Some(MAX_TEMPORAL_RADIUS + 1);
        assert!(too_far.validate().unwrap_err().contains("temporalRadius"));
    }

    #[test]
    fn derive_pool_key_ignores_undeclared_params_and_tracks_declared_inputs() {
        let m = test_manifest("org.test.cache.derive", 16, true, false);
        let pool = m.cache.pool("depth").unwrap();
        let p_a = PluginParams { manifest: &m, flat: &[2.0, 0.1], texts: &[] };
        let p_grade_changed = PluginParams { manifest: &m, flat: &[2.0, 0.9], texts: &[] };
        let p_quality_changed = PluginParams { manifest: &m, flat: &[3.0, 0.1], texts: &[] };
        let ih1 = Some(hash_pixels_128(&[[0.0, 0.5, 1.0, 1.0]]));
        let ih1_neg_zero = Some(hash_pixels_128(&[[-0.0, 0.5, 1.0, 1.0]]));
        let ih2 = Some(hash_pixels_128(&[[0.2, 0.5, 1.0, 1.0]]));

        let k_a = derive_pool_key(&m, pool, 4, 4, 1.0, ih1, 0.0, &p_a, b"v1");
        assert_eq!(k_a, derive_pool_key(&m, pool, 4, 4, 1.0, ih1_neg_zero, 5.0, &p_grade_changed, b"v1"));
        assert_ne!(k_a, derive_pool_key(&m, pool, 4, 4, 1.0, ih1, 0.0, &p_quality_changed, b"v1"));
        assert_ne!(k_a, derive_pool_key(&m, pool, 4, 4, 1.0, ih2, 0.0, &p_a, b"v1"));
        assert_ne!(k_a, derive_pool_key(&m, pool, 4, 4, 1.0, ih1, 0.0, &p_a, b"v2"));
    }

    #[test]
    fn instance_isolation_and_per_pool_cap_and_accountant_eviction() {
        let _guard = serial_test();
        purge();

        let scoped = test_manifest("org.test.cache.scoped", 0, true, false);
        assert!(put(&scoped, "depth", 10, b"k", vec![1, 2, 3], 500));
        assert_eq!(get(&scoped, "depth", 10, b"k").as_deref(), Some(&[1, 2, 3][..]));
        assert!(get(&scoped, "depth", 20, b"k").is_none());

        let shared = test_manifest("org.test.cache.shared", 0, false, false);
        assert!(put(&shared, "depth", 10, b"k", vec![9, 8], 500));
        assert_eq!(get(&shared, "depth", 20, b"k").as_deref(), Some(&[9, 8][..]));

        // Undeclared pool is refused.
        assert!(!put(&shared, "unknown", 10, b"k", vec![1], 1));
        assert!(get(&shared, "unknown", 10, b"k").is_none());

        // Per-pool max_mb cap (1 MiB) evicts older entry in the same pool.
        let capped = test_manifest("org.test.cache.capped", 1, true, false);
        let chunk = vec![7u8; 600 * 1024];
        assert!(put(&capped, "depth", 1, b"first", chunk.clone(), 100));
        assert!(put(&capped, "depth", 1, b"second", chunk, 100));
        assert!(get(&capped, "depth", 1, b"first").is_none(), "first entry evicted by pool cap");
        assert!(get(&capped, "depth", 1, b"second").is_some());

        // Held Arc is skipped by oldest() / drop_oldest(); releasing it allows eviction and tracks refill.
        purge();
        assert!(put(&scoped, "depth", 1, b"a", vec![1; 16], 200));
        let held = get(&scoped, "depth", 1, b"a").unwrap();
        assert!(oldest().is_none());
        assert_eq!(drop_oldest(), 0);
        drop(held);
        assert_eq!(oldest().map(|e| e.bytes), Some(16));
        assert_eq!(drop_oldest(), 16);
        assert_eq!(bytes(), 0);
        assert!(get(&scoped, "depth", 1, b"a").is_none());
        assert!(refills() >= 1);
    }

    #[test]
    fn clear_pool_respects_per_instance_scope() {
        let _guard = serial_test();
        let scoped = test_manifest("org.test.cache.clear.scoped", 0, true, false);
        assert!(put(&scoped, "depth", 1, b"k", vec![1], 10));
        assert!(put(&scoped, "depth", 2, b"k", vec![2], 10));
        clear_pool(&scoped, "depth", 1);
        assert!(get(&scoped, "depth", 1, b"k").is_none());
        assert!(get(&scoped, "depth", 2, b"k").is_some());
    }
}
