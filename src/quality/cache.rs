//! 进程级探测测量缓存。设计见 `docs/superpowers/specs/2026-12-15-quality-task-queue-design.md` §11。

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::quality::identity::{encode_length_prefixed, sha256_hex};
use crate::quality::probe::{ProbeLimits, ProbeMode};
use crate::quality::task_store::StoredMeasurement;

/// 缓存 key 的域分隔与版本前缀。
pub const PROBE_CACHE_KEY_DOMAIN: &str = "quality-probe-cache:v1";

/// 规范化编码并散列后的缓存 key。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProbeCacheKey(String);

impl ProbeCacheKey {
    /// 十六进制 SHA-256。日志只使用该值，不输出 URL 或请求头。
    pub fn as_hex(&self) -> &str {
        &self.0
    }
}

/// 构成探测缓存 key 的输入。
#[derive(Debug, Clone)]
pub struct ProbeKeyInputs<'a> {
    pub actual_url: &'a str,
    /// 解析脚本、参数与配置 URL 的指纹。
    pub resolver_fingerprint: &'a str,
    pub mode: ProbeMode,
    pub ffprobe_executed: bool,
    pub ffprobe_ready: bool,
    pub max_resolution_px: Option<u32>,
    pub limits: &'a ProbeLimits,
    /// 实际发送的请求头。名称转小写后排序，值保持原样。
    pub headers: &'a [(String, String)],
    pub proxy_identity: &'a str,
}

/// 计算探测缓存 key。规则见 Spec §11.2。
///
/// 使用带长度前缀的规范编码，再做 SHA-256。`ffprobe_path` 不进入 key。
pub fn probe_cache_key(inputs: &ProbeKeyInputs<'_>) -> ProbeCacheKey {
    let mode = match inputs.mode {
        ProbeMode::Reachability => 0u8,
        ProbeMode::Playlist => 1,
        ProbeMode::Speed => 2,
        ProbeMode::Full => 3,
    };
    let max_resolution_px = match inputs.max_resolution_px {
        Some(px) => {
            let mut encoded = Vec::with_capacity(5);
            encoded.push(1);
            encoded.extend_from_slice(&px.to_be_bytes());
            encoded
        }
        None => vec![0],
    };

    let limits = inputs.limits;
    let timeout = duration_millis(limits.timeout);
    let speed_timeout = duration_millis(limits.speed_timeout);
    let max_playlist_bytes = (limits.max_playlist_bytes as u64).to_be_bytes();
    let max_sample_bytes = limits.max_sample_bytes.to_be_bytes();
    let max_sample_secs = limits.max_sample_secs.to_bits().to_be_bytes();
    let sample_segments = (limits.sample_segments as u64).to_be_bytes();
    let ffprobe_timeout = duration_millis(limits.ffprobe_timeout);
    let ffprobe_sample_bytes = (limits.ffprobe_sample_bytes as u64).to_be_bytes();
    let ffprobe_min_speed_mib = limits.ffprobe_min_speed_mib.to_bits().to_be_bytes();

    let mut headers: Vec<(String, &str)> = inputs
        .headers
        .iter()
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.as_str()))
        .collect();
    headers.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    let header_count = (headers.len() as u64).to_be_bytes();

    let mode = [mode];
    let ffprobe_executed = [u8::from(inputs.ffprobe_executed)];
    let ffprobe_ready = [u8::from(inputs.ffprobe_ready)];
    let limits_ffprobe = [u8::from(limits.ffprobe)];
    let limits_ffprobe_ready = [u8::from(limits.ffprobe_ready)];

    let mut fields: Vec<&[u8]> = Vec::with_capacity(18 + headers.len() * 2);
    fields.push(inputs.actual_url.as_bytes());
    fields.push(inputs.resolver_fingerprint.as_bytes());
    fields.push(&mode);
    fields.push(&ffprobe_executed);
    fields.push(&ffprobe_ready);
    fields.push(&max_resolution_px);
    fields.push(&timeout);
    fields.push(&speed_timeout);
    fields.push(&max_playlist_bytes);
    fields.push(&max_sample_bytes);
    fields.push(&max_sample_secs);
    fields.push(&sample_segments);
    fields.push(&limits_ffprobe);
    fields.push(&limits_ffprobe_ready);
    fields.push(&ffprobe_timeout);
    fields.push(&ffprobe_sample_bytes);
    fields.push(&ffprobe_min_speed_mib);
    fields.push(&header_count);
    for (name, value) in &headers {
        fields.push(name.as_bytes());
        fields.push(value.as_bytes());
    }
    fields.push(inputs.proxy_identity.as_bytes());

    let mut payload = PROBE_CACHE_KEY_DOMAIN.as_bytes().to_vec();
    payload.extend_from_slice(&encode_length_prefixed(&fields));
    ProbeCacheKey(sha256_hex(&payload))
}

fn duration_millis(duration: Duration) -> [u8; 16] {
    duration.as_millis().to_be_bytes()
}

/// 一次测量的能力位。用于判断缓存条目能否满足本次档位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub reachability: bool,
    pub playlist: bool,
    pub speed: bool,
    pub ffprobe: bool,
}

impl Capabilities {
    /// 给定档位与 ffprobe 要求所需的能力位。
    pub fn required(mode: ProbeMode, ffprobe: bool) -> Self {
        match mode {
            ProbeMode::Reachability => Self {
                reachability: true,
                playlist: false,
                speed: false,
                ffprobe: false,
            },
            ProbeMode::Playlist => Self {
                reachability: true,
                playlist: true,
                speed: false,
                ffprobe: false,
            },
            ProbeMode::Speed => Self {
                reachability: true,
                playlist: true,
                speed: true,
                ffprobe: false,
            },
            ProbeMode::Full => Self {
                reachability: true,
                playlist: true,
                speed: true,
                ffprobe,
            },
        }
    }

    /// 本能力位是否覆盖所需能力位。
    pub fn covers(&self, required: Self) -> bool {
        (!required.reachability || self.reachability)
            && (!required.playlist || self.playlist)
            && (!required.speed || self.speed)
            && (!required.ffprobe || self.ffprobe)
    }
}

/// 缓存中的真实探测结果。
#[derive(Debug, Clone)]
pub struct CachedProbe {
    pub measurement: StoredMeasurement,
    pub mode: ProbeMode,
    pub capabilities: Capabilities,
    pub measured_at: i64,
    pub complete: bool,
}

/// 缓存查询结果。
#[derive(Debug, Clone)]
pub enum CacheLookup {
    Hit(CachedProbe),
    Expired,
    Miss,
}

/// 缓存统计。清空后累计计数保留，`entries` 与 `epoch` 为当前值。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CacheStats {
    pub entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub expired: u64,
    pub evicted: u64,
    pub single_flight_merged: u64,
    pub bypassed: u64,
    pub epoch: u64,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    probe: CachedProbe,
    inserted_at: Instant,
    last_used: u64,
}

#[derive(Debug)]
struct CacheInner {
    entries: HashMap<ProbeCacheKey, CacheEntry>,
    enabled: bool,
    ttl_secs: u64,
    max_entries: usize,
    epoch: u64,
    tick: u64,
    hits: u64,
    misses: u64,
    expired: u64,
    evicted: u64,
    single_flight_merged: u64,
    bypassed: u64,
}

impl CacheInner {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            enabled: false,
            ttl_secs: 0,
            max_entries: 0,
            epoch: 0,
            tick: 0,
            hits: 0,
            misses: 0,
            expired: 0,
            evicted: 0,
            single_flight_merged: 0,
            bypassed: 0,
        }
    }

    fn ttl(&self) -> Duration {
        Duration::from_secs(self.ttl_secs)
    }

    fn is_expired(&self, entry: &CacheEntry, now: Instant) -> bool {
        now.saturating_duration_since(entry.inserted_at) >= self.ttl()
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// 删除所有过期条目。返回删除数。
    fn purge_expired(&mut self, now: Instant) -> usize {
        if self.ttl_secs == 0 {
            return 0;
        }
        let ttl = self.ttl();
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.inserted_at) < ttl);
        before - self.entries.len()
    }

    /// 按最久未用顺序裁剪到容量上限。返回驱逐数。
    fn trim_to_capacity(&mut self) -> usize {
        if self.entries.len() <= self.max_entries {
            return 0;
        }
        let excess = self.entries.len() - self.max_entries;
        if excess == 1 {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                if self.entries.remove(&oldest).is_some() {
                    self.evicted += 1;
                }
            }
            return 1;
        }
        let mut order: Vec<(u64, ProbeCacheKey)> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.last_used, key.clone()))
            .collect();
        order.sort_unstable_by_key(|(last_used, _)| *last_used);
        for (_, key) in order.into_iter().take(excess) {
            if self.entries.remove(&key).is_some() {
                self.evicted += 1;
            }
        }
        excess
    }
}

/// 进程级探测测量缓存。每个 worker 共享一个实例。
pub struct ProbeCache {
    inner: Mutex<CacheInner>,
}

impl Default for ProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ProbeCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CacheInner::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CacheInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 应用配置。
    ///
    /// `enabled=false` 或 `ttl=0` 时清空条目并递增 epoch。
    /// `max_entries` 缩小时立即裁剪最旧条目。返回本次是否递增了 epoch。
    pub fn configure(&self, enabled: bool, ttl_secs: u64, max_entries: usize) -> bool {
        let mut inner = self.lock();
        inner.enabled = enabled && ttl_secs > 0;
        inner.ttl_secs = ttl_secs;
        inner.max_entries = max_entries;
        if !inner.enabled {
            inner.entries.clear();
            inner.epoch = inner.epoch.wrapping_add(1);
            return true;
        }
        inner.trim_to_capacity();
        false
    }

    pub fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// 清空全部条目并递增 epoch。累计统计保留。
    pub fn clear_and_bump_epoch(&self) -> u64 {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.epoch
    }

    /// 查询缓存。TTL 按传入的单调时钟判断。
    pub fn get(&self, key: &ProbeCacheKey, now: Instant, epoch: u64) -> CacheLookup {
        let mut inner = self.lock();
        if !inner.enabled || inner.ttl_secs == 0 || inner.epoch != epoch {
            return CacheLookup::Miss;
        }
        let Some(entry) = inner.entries.get(key) else {
            inner.misses += 1;
            return CacheLookup::Miss;
        };
        if inner.is_expired(entry, now) {
            inner.entries.remove(key);
            inner.expired += 1;
            return CacheLookup::Expired;
        }
        let probe = entry.probe.clone();
        let tick = inner.next_tick();
        if let Some(entry) = inner.entries.get_mut(key) {
            entry.last_used = tick;
        }
        inner.hits += 1;
        CacheLookup::Hit(probe)
    }

    /// 写入缓存。禁用、TTL=0、epoch 不匹配、探测错误或不完整测量不写入。
    pub fn put(&self, key: ProbeCacheKey, value: CachedProbe, now: Instant, epoch: u64) -> bool {
        let mut inner = self.lock();
        if !inner.enabled || inner.ttl_secs == 0 || inner.max_entries == 0 || inner.epoch != epoch {
            return false;
        }
        if value.measurement.probe_error || !value.complete || !value.measurement.complete {
            return false;
        }
        inner.purge_expired(now);
        let tick = inner.next_tick();
        inner.entries.insert(
            key,
            CacheEntry {
                probe: value,
                inserted_at: now,
                last_used: tick,
            },
        );
        inner.trim_to_capacity();
        true
    }

    /// 按 key 删除条目。返回实际删除数。
    pub fn remove_keys(&self, keys: &[ProbeCacheKey]) -> usize {
        let mut inner = self.lock();
        let mut removed = 0;
        for key in keys {
            if inner.entries.remove(key).is_some() {
                removed += 1;
            }
        }
        removed
    }

    pub fn stats(&self) -> CacheStats {
        let inner = self.lock();
        CacheStats {
            entries: inner.entries.len(),
            hits: inner.hits,
            misses: inner.misses,
            expired: inner.expired,
            evicted: inner.evicted,
            single_flight_merged: inner.single_flight_merged,
            bypassed: inner.bypassed,
            epoch: inner.epoch,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::probe::{ProbeLimits, ProbeMode};
    use crate::quality::task_store::StoredMeasurement;
    use std::time::{Duration, Instant};

    fn limits() -> ProbeLimits {
        ProbeLimits::for_test()
    }

    fn inputs<'a>(
        url: &'a str,
        limits: &'a ProbeLimits,
        headers: &'a [(String, String)],
    ) -> ProbeKeyInputs<'a> {
        ProbeKeyInputs {
            actual_url: url,
            resolver_fingerprint: "r0",
            mode: ProbeMode::Speed,
            ffprobe_executed: false,
            ffprobe_ready: false,
            max_resolution_px: None,
            limits,
            headers,
            proxy_identity: "direct",
        }
    }

    fn cached_probe() -> CachedProbe {
        CachedProbe {
            measurement: StoredMeasurement {
                reachable: true,
                probe_error: false,
                error: None,
                http_status: Some(200),
                delay_ms: Some(12),
                speed_mib: Some(4.0),
                width: None,
                height: None,
                bytes: 1024,
                complete: true,
            },
            mode: ProbeMode::Speed,
            capabilities: Capabilities::required(ProbeMode::Speed, false),
            measured_at: 1_700_000_000,
            complete: true,
        }
    }

    fn key_for(n: usize, limits: &ProbeLimits) -> ProbeCacheKey {
        let url = format!("http://a/{n}");
        probe_cache_key(&inputs(&url, limits, &[]))
    }

    #[test]
    fn probe_cache_key_changes_for_every_measurement_input() {
        let base_limits = limits();
        let headers = vec![("Authorization".to_string(), "Bearer A".to_string())];
        let base = probe_cache_key(&inputs("http://a/live.m3u8", &base_limits, &headers));
        let check =
            |key: ProbeCacheKey, label: &str| assert_ne!(key, base, "{label} 未进入缓存 key");

        let mut changed = inputs("http://a/other.m3u8", &base_limits, &headers);
        assert_eq!(changed.actual_url, "http://a/other.m3u8");
        check(probe_cache_key(&changed), "actual_url");

        changed = inputs("http://a/live.m3u8", &base_limits, &headers);
        changed.resolver_fingerprint = "r1";
        check(probe_cache_key(&changed), "resolver_fingerprint");

        for mode in [
            ProbeMode::Reachability,
            ProbeMode::Playlist,
            ProbeMode::Full,
        ] {
            changed = inputs("http://a/live.m3u8", &base_limits, &headers);
            changed.mode = mode;
            check(probe_cache_key(&changed), "mode");
        }

        changed = inputs("http://a/live.m3u8", &base_limits, &headers);
        changed.ffprobe_executed = true;
        check(probe_cache_key(&changed), "ffprobe_executed");

        changed = inputs("http://a/live.m3u8", &base_limits, &headers);
        changed.ffprobe_ready = true;
        check(probe_cache_key(&changed), "ffprobe_ready");

        changed = inputs("http://a/live.m3u8", &base_limits, &headers);
        changed.max_resolution_px = Some(1280 * 720);
        check(probe_cache_key(&changed), "max_resolution_px");

        let with_limits = |f: fn(&mut ProbeLimits)| {
            let mut changed_limits = limits();
            f(&mut changed_limits);
            let input = inputs("http://a/live.m3u8", &changed_limits, &headers);
            probe_cache_key(&input)
        };
        check(
            with_limits(|limits| limits.timeout = Duration::from_secs(3)),
            "timeout",
        );
        check(
            with_limits(|limits| limits.speed_timeout = Duration::from_secs(3)),
            "speed_timeout",
        );
        check(
            with_limits(|limits| limits.max_playlist_bytes += 1),
            "max_playlist_bytes",
        );
        check(
            with_limits(|limits| limits.max_sample_bytes += 1),
            "max_sample_bytes",
        );
        check(
            with_limits(|limits| limits.max_sample_secs += 0.5),
            "max_sample_secs",
        );
        check(
            with_limits(|limits| limits.sample_segments += 1),
            "sample_segments",
        );
        check(
            with_limits(|limits| limits.ffprobe = true),
            "limits.ffprobe",
        );
        check(
            with_limits(|limits| limits.ffprobe_ready = true),
            "limits.ffprobe_ready",
        );
        check(
            with_limits(|limits| limits.ffprobe_timeout = Duration::from_secs(3)),
            "ffprobe_timeout",
        );
        check(
            with_limits(|limits| limits.ffprobe_sample_bytes += 1),
            "ffprobe_sample_bytes",
        );
        check(
            with_limits(|limits| limits.ffprobe_min_speed_mib += 0.5),
            "ffprobe_min_speed_mib",
        );
        assert_eq!(
            with_limits(|limits| limits.ffprobe_path = "/tmp/other-ffprobe".into()),
            base,
            "ffprobe_path 不进入缓存 key"
        );

        let other_headers = vec![("Authorization".to_string(), "Bearer B".to_string())];
        check(
            probe_cache_key(&inputs("http://a/live.m3u8", &base_limits, &other_headers)),
            "headers value",
        );

        changed = inputs("http://a/live.m3u8", &base_limits, &headers);
        changed.proxy_identity = "proxy-1";
        check(probe_cache_key(&changed), "proxy_identity");
    }

    #[test]
    fn headers_are_normalized_by_name_case_and_order() {
        let base_limits = limits();
        let key = |headers: &[(String, String)]| {
            probe_cache_key(&inputs("http://a/live.m3u8", &base_limits, headers))
        };
        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());

        let upper = vec![pair("Authorization", "A")];
        let lower = vec![pair("authorization", "A")];
        assert_eq!(key(&upper), key(&lower), "header 名称大小写归一");

        let ordered = vec![pair("Authorization", "A"), pair("User-Agent", "UA")];
        let swapped = vec![pair("User-Agent", "UA"), pair("Authorization", "A")];
        assert_eq!(key(&ordered), key(&swapped), "header 顺序归一");

        let duplicate_a = vec![pair("X-Token", "1"), pair("X-Token", "2")];
        let duplicate_b = vec![pair("X-Token", "2"), pair("X-Token", "1")];
        assert_eq!(key(&duplicate_a), key(&duplicate_b), "同名 header 顺序归一");

        let value_changed = vec![pair("Authorization", "B")];
        assert_ne!(key(&upper), key(&value_changed), "header 值不同则 key 不同");

        let name_changed = vec![pair("Cookie", "A")];
        assert_ne!(
            key(&upper),
            key(&name_changed),
            "header 名称不同则 key 不同"
        );
        assert_ne!(key(&upper), key(&[]), "有无 header 则 key 不同");
    }

    #[test]
    fn key_is_length_prefixed_sha256() {
        let base_limits = limits();
        let with_parts = |url: &str, resolver: &str| {
            let mut input = inputs(url, &base_limits, &[]);
            input.resolver_fingerprint = resolver;
            probe_cache_key(&input)
        };
        let key = with_parts("http://a/1", "r0");
        assert_eq!(key.as_hex().len(), 64);
        assert!(key.as_hex().chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(
            with_parts("ab", "c"),
            with_parts("a", "bc"),
            "字段边界必须由长度前缀区分"
        );
    }

    #[test]
    fn cache_key_includes_mode_so_modes_never_share_entries() {
        let base_limits = limits();
        let full_input = ProbeKeyInputs {
            mode: ProbeMode::Full,
            ..inputs("http://a/live.m3u8", &base_limits, &[])
        };
        let playlist_input = ProbeKeyInputs {
            mode: ProbeMode::Playlist,
            ..inputs("http://a/live.m3u8", &base_limits, &[])
        };
        let full_key = probe_cache_key(&full_input);
        let playlist_key = probe_cache_key(&playlist_input);
        assert_ne!(full_key, playlist_key);

        let cache = ProbeCache::new();
        cache.configure(true, 10, 16);
        let now = Instant::now();
        let mut probe = cached_probe();
        probe.mode = ProbeMode::Full;
        probe.capabilities = Capabilities::required(ProbeMode::Full, true);
        assert!(cache.put(full_key.clone(), probe, now, cache.epoch()));
        assert!(matches!(
            cache.get(&full_key, now, cache.epoch()),
            CacheLookup::Hit(_)
        ));
        assert!(matches!(
            cache.get(&playlist_key, now, cache.epoch()),
            CacheLookup::Miss
        ));
    }

    #[test]
    fn cache_ttl_expiry_uses_monotonic_now() {
        let cache = ProbeCache::new();
        cache.configure(true, 10, 16);
        let t0 = Instant::now();
        let key = probe_cache_key(&inputs("http://a/1", &limits(), &[]));
        cache.put(key.clone(), cached_probe(), t0, cache.epoch());
        assert!(matches!(
            cache.get(&key, t0 + Duration::from_secs(9), cache.epoch()),
            CacheLookup::Hit(_)
        ));
        assert!(matches!(
            cache.get(&key, t0 + Duration::from_secs(10), cache.epoch()),
            CacheLookup::Expired
        ));
        assert!(matches!(
            cache.get(&key, t0 + Duration::from_secs(10), cache.epoch()),
            CacheLookup::Miss
        ));
        let stats = cache.stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.expired, 1);
        assert_eq!(stats.misses, 1);
    }

    #[test]
    fn cache_lru_evicts_oldest_and_limits_entries() {
        let cache = ProbeCache::new();
        assert!(!cache.configure(true, 60, 2));
        let now = Instant::now();
        let base_limits = limits();
        let k1 = key_for(1, &base_limits);
        let k2 = key_for(2, &base_limits);
        let k3 = key_for(3, &base_limits);
        assert!(cache.put(k1.clone(), cached_probe(), now, cache.epoch()));
        assert!(cache.put(k2.clone(), cached_probe(), now, cache.epoch()));
        assert!(matches!(
            cache.get(&k1, now, cache.epoch()),
            CacheLookup::Hit(_)
        ));
        assert!(cache.put(k3.clone(), cached_probe(), now, cache.epoch()));

        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.evicted, 1);
        assert!(matches!(
            cache.get(&k2, now, cache.epoch()),
            CacheLookup::Miss
        ));
        assert!(matches!(
            cache.get(&k1, now, cache.epoch()),
            CacheLookup::Hit(_)
        ));
        assert!(matches!(
            cache.get(&k3, now, cache.epoch()),
            CacheLookup::Hit(_)
        ));

        // 更新已有条目不会增加条目数或驱逐。
        assert!(cache.put(k1.clone(), cached_probe(), now, cache.epoch()));
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.evicted, 1);
    }

    #[test]
    fn epoch_bump_rejects_stale_put_and_clear_removes_all() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let base_limits = limits();
        let k1 = key_for(1, &base_limits);
        let k2 = key_for(2, &base_limits);
        let k_missing = key_for(9, &base_limits);
        let stale = cache.epoch();

        assert!(cache.put(k1.clone(), cached_probe(), now, stale));
        assert!(matches!(cache.get(&k1, now, stale), CacheLookup::Hit(_)));
        assert!(matches!(
            cache.get(&k_missing, now, stale),
            CacheLookup::Miss
        ));
        let before = cache.stats();
        assert_eq!(before.hits, 1);
        assert_eq!(before.misses, 1);

        let epoch = cache.clear_and_bump_epoch();
        assert_eq!(epoch, stale + 1);
        assert_eq!(cache.epoch(), epoch);
        assert_eq!(cache.stats().entries, 0);

        assert!(!cache.put(k1.clone(), cached_probe(), now, stale));
        assert!(matches!(cache.get(&k1, now, stale), CacheLookup::Miss));
        assert!(cache.put(k2.clone(), cached_probe(), now, epoch));
        assert!(matches!(cache.get(&k2, now, epoch), CacheLookup::Hit(_)));
        let after = cache.stats();
        assert_eq!(after.entries, 1);
        assert_eq!(after.hits, before.hits + 1);
        assert_eq!(after.misses, before.misses);
        assert_eq!(after.expired, before.expired);
        assert_eq!(after.evicted, before.evicted);
    }

    #[test]
    fn reconfigure_shrinks_entries_and_disabling_bumps_epoch() {
        let cache = ProbeCache::new();
        assert!(!cache.configure(true, 60, 4));
        let now = Instant::now();
        let base_limits = limits();
        let keys: Vec<_> = (0..4).map(|n| key_for(n, &base_limits)).collect();
        for key in &keys {
            assert!(cache.put(key.clone(), cached_probe(), now, cache.epoch()));
        }
        assert!(matches!(
            cache.get(&keys[0], now, cache.epoch()),
            CacheLookup::Hit(_)
        ));
        let hits_before = cache.stats().hits;

        let epoch_before = cache.epoch();
        assert!(!cache.configure(true, 60, 2));
        assert_eq!(cache.epoch(), epoch_before);
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.evicted, 2);
        assert!(matches!(
            cache.get(&keys[0], now, cache.epoch()),
            CacheLookup::Hit(_)
        ));
        assert!(matches!(
            cache.get(&keys[3], now, cache.epoch()),
            CacheLookup::Hit(_)
        ));
        assert!(matches!(
            cache.get(&keys[1], now, cache.epoch()),
            CacheLookup::Miss
        ));
        assert!(matches!(
            cache.get(&keys[2], now, cache.epoch()),
            CacheLookup::Miss
        ));

        assert!(cache.configure(false, 60, 2), "关闭缓存清空并递增 epoch");
        assert_eq!(cache.epoch(), epoch_before + 1);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().hits, hits_before + 2, "清空不清累计计数");
        assert!(!cache.configure(true, 60, 2), "恢复开启不再递增 epoch");
        assert_eq!(cache.stats().entries, 0, "恢复开启不复活旧条目");
        assert!(matches!(
            cache.get(&keys[3], now, cache.epoch()),
            CacheLookup::Miss
        ));

        assert!(cache.put(keys[0].clone(), cached_probe(), now, cache.epoch()));
        let epoch_before_zero = cache.epoch();
        assert!(cache.configure(true, 0, 2), "ttl=0 清空并递增 epoch");
        assert_eq!(cache.epoch(), epoch_before_zero + 1);
        assert_eq!(cache.stats().entries, 0);
        assert!(!cache.put(keys[0].clone(), cached_probe(), now, cache.epoch()));
        assert!(!cache.configure(true, 60, 2));
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn remove_keys_deletes_only_requested_keys() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let base_limits = limits();
        let k1 = key_for(1, &base_limits);
        let k2 = key_for(2, &base_limits);
        cache.put(k1.clone(), cached_probe(), now, cache.epoch());
        cache.put(k2.clone(), cached_probe(), now, cache.epoch());
        assert_eq!(cache.remove_keys(std::slice::from_ref(&k1)), 1);
        assert_eq!(cache.remove_keys(std::slice::from_ref(&k1)), 0);
        assert_eq!(cache.stats().entries, 1);
        assert!(matches!(
            cache.get(&k2, now, cache.epoch()),
            CacheLookup::Hit(_)
        ));
    }

    #[test]
    fn cache_refuses_incomplete_and_probe_error_measurements() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let base_limits = limits();
        let key = key_for(1, &base_limits);

        let mut probe_error = cached_probe();
        probe_error.measurement.probe_error = true;
        assert!(!cache.put(key.clone(), probe_error, now, cache.epoch()));

        let mut incomplete = cached_probe();
        incomplete.complete = false;
        assert!(!cache.put(key.clone(), incomplete, now, cache.epoch()));

        let mut measurement_incomplete = cached_probe();
        measurement_incomplete.measurement.complete = false;
        assert!(!cache.put(key.clone(), measurement_incomplete, now, cache.epoch()));

        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn capabilities_required_and_covers_match_mode_hierarchy() {
        let reach = Capabilities::required(ProbeMode::Reachability, true);
        assert_eq!(
            reach,
            Capabilities {
                reachability: true,
                playlist: false,
                speed: false,
                ffprobe: false,
            }
        );
        let playlist = Capabilities::required(ProbeMode::Playlist, true);
        assert!(playlist.playlist && playlist.reachability && !playlist.speed);
        let speed = Capabilities::required(ProbeMode::Speed, true);
        assert!(speed.playlist && speed.speed && !speed.ffprobe);
        let full_no_ffprobe = Capabilities::required(ProbeMode::Full, false);
        assert!(
            full_no_ffprobe.reachability
                && full_no_ffprobe.playlist
                && full_no_ffprobe.speed
                && !full_no_ffprobe.ffprobe
        );
        let full_ffprobe = Capabilities::required(ProbeMode::Full, true);
        assert!(full_ffprobe.ffprobe);

        assert!(full_ffprobe.covers(speed));
        assert!(speed.covers(playlist));
        assert!(playlist.covers(reach));
        assert!(!reach.covers(playlist));
        assert!(!playlist.covers(speed));
        assert_eq!(speed, full_no_ffprobe, "未启用 ffprobe 的 Full 等同 Speed");
        assert!(!speed.covers(full_ffprobe));
        assert!(!full_no_ffprobe.covers(full_ffprobe));
        let mut skipped_ffprobe = full_ffprobe;
        skipped_ffprobe.ffprobe = false;
        assert!(!skipped_ffprobe.covers(full_ffprobe));
    }
}
