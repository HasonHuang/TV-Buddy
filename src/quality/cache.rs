//! 进程级探测测量缓存。设计见 `docs/superpowers/specs/2026-12-15-quality-task-queue-design.md` §11。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::watch;

use crate::quality::identity::{encode_length_prefixed, sha256_hex};
use crate::quality::probe::{ProbeLimits, ProbeMode};
use crate::quality::queue::CancelFlag;
use crate::quality::task_store::StoredMeasurement;

/// 缓存 key 的域分隔与版本前缀。
pub const PROBE_CACHE_KEY_DOMAIN: &str = "quality-probe-cache:v1";

/// 在途 single-flight 条目容量上限。超过后不再合并，直接独立探测。
const MAX_INFLIGHT_FLIGHTS: usize = 4096;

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

/// 缓存 key 的字段收集器：域前缀 + 长度前缀 + SHA-256 十六进制。
pub(crate) struct CacheKeyBuilder {
    domain: &'static str,
    fields: Vec<Vec<u8>>,
}

impl CacheKeyBuilder {
    pub(crate) fn new(domain: &'static str) -> Self {
        Self {
            domain,
            fields: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, field: impl AsRef<[u8]>) {
        self.fields.push(field.as_ref().to_vec());
    }

    pub(crate) fn finish(self) -> String {
        let fields: Vec<&[u8]> = self.fields.iter().map(Vec::as_slice).collect();
        let mut payload = self.domain.as_bytes().to_vec();
        payload.extend_from_slice(&encode_length_prefixed(&fields));
        sha256_hex(&payload)
    }
}

/// 探测档位编码。各缓存 key 共用。
pub(crate) fn push_probe_mode(builder: &mut CacheKeyBuilder, mode: ProbeMode) {
    let mode = match mode {
        ProbeMode::Reachability => 0u8,
        ProbeMode::Playlist => 1,
        ProbeMode::Speed => 2,
        ProbeMode::Full => 3,
    };
    builder.push([mode]);
}

/// 分辨率上限编码。`None` 与 `Some` 显式区分。
pub(crate) fn push_max_resolution_px(
    builder: &mut CacheKeyBuilder,
    max_resolution_px: Option<u32>,
) {
    match max_resolution_px {
        Some(px) => {
            let mut encoded = Vec::with_capacity(5);
            encoded.push(1);
            encoded.extend_from_slice(&px.to_be_bytes());
            builder.push(encoded);
        }
        None => builder.push([0u8]),
    }
}

fn duration_millis(duration: Duration) -> [u8; 16] {
    duration.as_millis().to_be_bytes()
}

/// 全部 ProbeLimits 参数的规范编码。`ffprobe_path` 不进入 key。
pub(crate) fn push_probe_limits(builder: &mut CacheKeyBuilder, limits: &ProbeLimits) {
    builder.push(duration_millis(limits.timeout));
    builder.push(duration_millis(limits.speed_timeout));
    builder.push((limits.max_playlist_bytes as u64).to_be_bytes());
    builder.push(limits.max_sample_bytes.to_be_bytes());
    builder.push(limits.max_sample_secs.to_bits().to_be_bytes());
    builder.push((limits.sample_segments as u64).to_be_bytes());
    builder.push([u8::from(limits.ffprobe)]);
    builder.push([u8::from(limits.ffprobe_ready)]);
    builder.push(duration_millis(limits.ffprobe_timeout));
    builder.push((limits.ffprobe_sample_bytes as u64).to_be_bytes());
    builder.push(limits.ffprobe_min_speed_mib.to_bits().to_be_bytes());
}

/// 请求头规范化：名称 trim + ASCII 小写，按名称与值排序，值保持原样。
fn normalized_headers(headers: &[(String, String)]) -> Vec<(String, &str)> {
    let mut headers: Vec<(String, &str)> = headers
        .iter()
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.as_str()))
        .collect();
    headers.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    headers
}

/// 写入请求头数量与规范化后的名称/值字段。
pub(crate) fn push_normalized_headers(builder: &mut CacheKeyBuilder, headers: &[(String, String)]) {
    let headers = normalized_headers(headers);
    builder.push((headers.len() as u64).to_be_bytes());
    for (name, value) in &headers {
        builder.push(name.as_bytes());
        builder.push(value.as_bytes());
    }
}

/// 计算探测缓存 key。规则见 Spec §11.2。
///
/// 使用带长度前缀的规范编码，再做 SHA-256。`ffprobe_path` 不进入 key。
pub fn probe_cache_key(inputs: &ProbeKeyInputs<'_>) -> ProbeCacheKey {
    let mut builder = CacheKeyBuilder::new(PROBE_CACHE_KEY_DOMAIN);
    builder.push(inputs.actual_url);
    builder.push(inputs.resolver_fingerprint);
    push_probe_mode(&mut builder, inputs.mode);
    builder.push([u8::from(inputs.ffprobe_executed)]);
    builder.push([u8::from(inputs.ffprobe_ready)]);
    push_max_resolution_px(&mut builder, inputs.max_resolution_px);
    push_probe_limits(&mut builder, inputs.limits);
    push_normalized_headers(&mut builder, inputs.headers);
    builder.push(inputs.proxy_identity);
    ProbeCacheKey(builder.finish())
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

/// single-flight 完成后传给等待者的真实探测结果。
#[derive(Debug, Clone)]
pub struct FlightOutcome {
    pub measurement: StoredMeasurement,
    pub measured_at: i64,
    /// `false` 表示不写缓存（probe_error、ffprobe_skipped、预算截断）。
    pub complete: bool,
    pub probe_group: String,
}

/// `join_flight` 的票据。调用方据此决定是否执行真实探测或等待。
#[derive(Debug)]
pub enum FlightTicket {
    Cached(CachedProbe),
    Leader(FlightLeader),
    Waiter(FlightWaiter),
}

/// 在途探测的 leader 句柄。未完成时 drop 会自动中止在途条目。
#[derive(Debug)]
pub struct FlightLeader {
    key: ProbeCacheKey,
    epoch: u64,
    flight_id: u64,
    required: Capabilities,
    probe_group: String,
    registered: bool,
    inner: Weak<Mutex<CacheInner>>,
}

impl FlightLeader {
    /// leader 的共享样本组标识。等待者拿到同一值。
    pub fn probe_group(&self) -> &str {
        &self.probe_group
    }

    /// leader 对应的缓存 key。
    pub fn key(&self) -> &ProbeCacheKey {
        &self.key
    }
}

impl Drop for FlightLeader {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        if let Some(inner) = self.inner.upgrade() {
            let mut inner = inner.lock().unwrap_or_else(|error| error.into_inner());
            abort_flight_locked(&mut inner, &self.key, self.flight_id);
        }
    }
}

/// 等待 in-flight 结果的句柄。
#[derive(Debug)]
pub struct FlightWaiter {
    receiver: watch::Receiver<Option<FlightSignal>>,
}

/// 等待者收到的结果或重试信号。
#[derive(Debug, Clone)]
enum FlightSignal {
    Shared(FlightOutcome),
    Cancelled,
    Retry,
}

/// `wait_flight` 的结果。
#[derive(Debug)]
pub enum FlightAwait {
    Shared(FlightOutcome),
    Cancelled,
    Retry,
}

#[derive(Debug)]
struct InFlight {
    flight_id: u64,
    epoch: u64,
    sender: watch::Sender<Option<FlightSignal>>,
}

/// 把能力位还原为用于元数据的实际档位。
fn mode_for_capabilities(capabilities: Capabilities) -> ProbeMode {
    if capabilities.ffprobe {
        ProbeMode::Full
    } else if capabilities.speed {
        ProbeMode::Speed
    } else if capabilities.playlist {
        ProbeMode::Playlist
    } else {
        ProbeMode::Reachability
    }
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
    inflight: HashMap<ProbeCacheKey, InFlight>,
    enabled: bool,
    ttl_secs: u64,
    max_entries: usize,
    epoch: u64,
    tick: u64,
    flight_seq: u64,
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
            inflight: HashMap::new(),
            enabled: false,
            ttl_secs: 0,
            max_entries: 0,
            epoch: 0,
            tick: 0,
            flight_seq: 0,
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

    /// 清空条目与在途表，通知等待者取消，并递增 epoch。
    fn clear_all(&mut self) -> u64 {
        self.entries.clear();
        let inflight = std::mem::take(&mut self.inflight);
        for (_, entry) in inflight {
            let _ = entry.sender.send(Some(FlightSignal::Cancelled));
        }
        self.epoch = self.epoch.wrapping_add(1);
        self.epoch
    }

    fn next_flight_id(&mut self) -> u64 {
        self.flight_seq = self.flight_seq.wrapping_add(1);
        self.flight_seq
    }

    /// 写入缓存。要求启用、TTL 与容量有效、epoch 一致、测量完整且非探测错误。
    fn put_locked(
        &mut self,
        key: ProbeCacheKey,
        mut value: CachedProbe,
        now: Instant,
        epoch: u64,
    ) -> bool {
        if !self.enabled || self.ttl_secs == 0 || self.max_entries == 0 || self.epoch != epoch {
            return false;
        }
        if value.measurement.probe_error || !value.complete || !value.measurement.complete {
            return false;
        }
        value.measurement.error = value
            .measurement
            .error
            .as_deref()
            .map(crate::quality::identity::sanitize_error_text);
        self.purge_expired(now);
        let tick = self.next_tick();
        self.entries.insert(
            key,
            CacheEntry {
                probe: value,
                inserted_at: now,
                last_used: tick,
            },
        );
        self.trim_to_capacity();
        true
    }

    /// 原子查缓存并更新 join 统计。调用方负责在途表判定。
    fn lookup_join(
        &mut self,
        key: &ProbeCacheKey,
        required: Capabilities,
        now: Instant,
    ) -> Option<CachedProbe> {
        if !self.enabled || self.ttl_secs == 0 || self.max_entries == 0 {
            return None;
        }
        enum Lookup {
            Miss,
            Expired,
            NotCovered,
            Hit(CachedProbe),
        }
        let lookup = match self.entries.get(key) {
            None => Lookup::Miss,
            Some(entry) => {
                if now.saturating_duration_since(entry.inserted_at) >= self.ttl() {
                    Lookup::Expired
                } else if !entry.probe.complete
                    || !entry.probe.measurement.complete
                    || entry.probe.measurement.probe_error
                    || !entry.probe.capabilities.covers(required)
                {
                    Lookup::NotCovered
                } else {
                    Lookup::Hit(entry.probe.clone())
                }
            }
        };
        match lookup {
            Lookup::Hit(probe) => {
                let tick = self.next_tick();
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.last_used = tick;
                }
                self.hits += 1;
                Some(probe)
            }
            Lookup::Expired => {
                self.entries.remove(key);
                self.expired += 1;
                None
            }
            Lookup::Miss | Lookup::NotCovered => {
                self.misses += 1;
                None
            }
        }
    }

    /// 若当前在途条目属于给定 flight_id，则移除并通知等待者重试。
    fn remove_inflight(&mut self, key: &ProbeCacheKey, flight_id: u64) -> Option<InFlight> {
        if self
            .inflight
            .get(key)
            .is_some_and(|entry| entry.flight_id == flight_id)
        {
            self.inflight.remove(key)
        } else {
            None
        }
    }
}

fn abort_flight_locked(inner: &mut CacheInner, key: &ProbeCacheKey, flight_id: u64) {
    if let Some(entry) = inner.remove_inflight(key, flight_id) {
        let _ = entry.sender.send(Some(FlightSignal::Retry));
    }
}

fn join_inflight_locked(
    inner_arc: &Arc<Mutex<CacheInner>>,
    inner: &mut CacheInner,
    key: ProbeCacheKey,
    epoch: u64,
    required: Capabilities,
) -> FlightTicket {
    if let Some(entry) = inner.inflight.get(&key) {
        if entry.epoch == epoch {
            inner.single_flight_merged = inner.single_flight_merged.saturating_add(1);
            return FlightTicket::Waiter(FlightWaiter {
                receiver: entry.sender.subscribe(),
            });
        }
        inner.inflight.remove(&key);
    }
    let flight_id = inner.next_flight_id();
    if inner.inflight.len() >= MAX_INFLIGHT_FLIGHTS {
        return FlightTicket::Leader(FlightLeader {
            key,
            epoch,
            flight_id,
            required,
            probe_group: uuid::Uuid::new_v4().to_string(),
            registered: false,
            inner: Arc::downgrade(inner_arc),
        });
    }
    let (sender, _receiver) = watch::channel(None);
    inner.inflight.insert(
        key.clone(),
        InFlight {
            flight_id,
            epoch,
            sender,
        },
    );
    FlightTicket::Leader(FlightLeader {
        key,
        epoch,
        flight_id,
        required,
        probe_group: uuid::Uuid::new_v4().to_string(),
        registered: true,
        inner: Arc::downgrade(inner_arc),
    })
}

/// 进程级探测测量缓存。每个 worker 共享一个实例。
pub struct ProbeCache {
    inner: Arc<Mutex<CacheInner>>,
}

impl Default for ProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ProbeCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(CacheInner::new())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CacheInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 应用配置。
    ///
    /// `enabled=false` 或 `ttl=0` 时：若缓存此前开启，或仍有条目/在途探测，
    /// 清空并递增 epoch；已关闭状态下重复配置不再次递增。
    /// `max_entries` 缩小时立即裁剪最旧条目。返回本次是否递增了 epoch。
    pub fn configure(&self, enabled: bool, ttl_secs: u64, max_entries: usize) -> bool {
        let mut inner = self.lock();
        let was_enabled = inner.enabled;
        inner.enabled = enabled && ttl_secs > 0;
        inner.ttl_secs = ttl_secs;
        inner.max_entries = max_entries;
        if !inner.enabled {
            if was_enabled || !inner.entries.is_empty() || !inner.inflight.is_empty() {
                inner.clear_all();
                return true;
            }
            return false;
        }
        inner.trim_to_capacity();
        false
    }

    pub fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// 清空全部条目与在途表并递增 epoch。等待者被取消，累计统计保留。
    pub fn clear_and_bump_epoch(&self) -> u64 {
        self.lock().clear_all()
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
        self.lock().put_locked(key, value, now, epoch)
    }

    /// 原子查缓存、合并同 key 在途探测或成为 leader。
    pub fn join_flight(
        &self,
        key: ProbeCacheKey,
        required: Capabilities,
        bypass: bool,
        now: Instant,
    ) -> FlightTicket {
        let mut inner = self.lock();
        let epoch = inner.epoch;
        if bypass {
            inner.bypassed += 1;
            return FlightTicket::Leader(FlightLeader {
                key,
                epoch,
                flight_id: 0,
                required,
                probe_group: uuid::Uuid::new_v4().to_string(),
                registered: false,
                inner: Arc::downgrade(&self.inner),
            });
        }
        if let Some(probe) = inner.lookup_join(&key, required, now) {
            return FlightTicket::Cached(probe);
        }
        join_inflight_locked(&self.inner, &mut inner, key, epoch, required)
    }

    /// 命中失败后重新加入 single-flight。跳过缓存读取与命中/未命中计数。
    pub(crate) fn join_flight_uncached(
        &self,
        key: ProbeCacheKey,
        required: Capabilities,
    ) -> FlightTicket {
        let mut inner = self.lock();
        let epoch = inner.epoch;
        join_inflight_locked(&self.inner, &mut inner, key, epoch, required)
    }

    /// 尝试复用已有结果：缓存命中或加入现有在途探测，绝不创建新的 leader。
    ///
    /// 用于 Host 合并前检查 URL 缓存/single-flight。缓存计数口径与 `join_flight`
    /// 一致；无可用缓存且无在途探测时返回 `None`。
    pub(crate) fn try_reuse_flight(
        &self,
        key: ProbeCacheKey,
        required: Capabilities,
        now: Instant,
    ) -> Option<FlightTicket> {
        let mut inner = self.lock();
        let epoch = inner.epoch;
        if let Some(probe) = inner.lookup_join(&key, required, now) {
            return Some(FlightTicket::Cached(probe));
        }
        let waiter = inner
            .inflight
            .get(&key)
            .and_then(|entry| (entry.epoch == epoch).then(|| entry.sender.subscribe()));
        if let Some(receiver) = waiter {
            inner.single_flight_merged = inner.single_flight_merged.saturating_add(1);
            return Some(FlightTicket::Waiter(FlightWaiter { receiver }));
        }
        inner.inflight.remove(&key);
        None
    }

    /// 把一次已计数的缓存命中改为未命中（命中失败转真实探测时使用）。
    pub(crate) fn mark_cached_hit_as_miss(&self) {
        let mut inner = self.lock();
        inner.hits = inner.hits.saturating_sub(1);
        inner.misses = inner.misses.saturating_add(1);
    }

    /// 原子完成 leader：写缓存（若可缓存且 epoch 一致）→ 移除在途 → 通知等待者。
    pub fn complete_flight(
        &self,
        mut leader: FlightLeader,
        outcome: FlightOutcome,
        now: Instant,
        cacheable: bool,
    ) -> bool {
        let registered = leader.registered;
        let flight_id = leader.flight_id;
        leader.registered = false;
        let mut inner = self.lock();
        if leader.epoch != inner.epoch {
            if registered {
                let _ = inner.remove_inflight(&leader.key, flight_id);
            }
            return false;
        }
        let mut wrote = false;
        if cacheable && outcome.complete {
            let cached = CachedProbe {
                measurement: outcome.measurement.clone(),
                mode: mode_for_capabilities(leader.required),
                capabilities: leader.required,
                measured_at: outcome.measured_at,
                complete: outcome.complete,
            };
            wrote = inner.put_locked(leader.key.clone(), cached, now, leader.epoch);
        }
        if registered {
            if let Some(entry) = inner.remove_inflight(&leader.key, flight_id) {
                let _ = entry.sender.send(Some(FlightSignal::Shared(outcome)));
            }
        }
        wrote
    }

    /// leader 取消或错误：移除在途并通知等待者 Retry。
    pub fn abort_flight(&self, mut leader: FlightLeader) {
        let registered = leader.registered;
        let flight_id = leader.flight_id;
        leader.registered = false;
        if registered {
            let mut inner = self.lock();
            abort_flight_locked(&mut inner, &leader.key, flight_id);
        }
    }

    /// 等待 single-flight 结果、取消或重试。
    pub async fn wait_flight(&self, waiter: FlightWaiter, cancel: CancelFlag) -> FlightAwait {
        let mut receiver = waiter.receiver;
        loop {
            if let Some(signal) = receiver.borrow().clone() {
                return match signal {
                    FlightSignal::Shared(outcome) => FlightAwait::Shared(outcome),
                    FlightSignal::Cancelled => FlightAwait::Cancelled,
                    FlightSignal::Retry => FlightAwait::Retry,
                };
            }
            if cancel.is_cancelled() {
                return FlightAwait::Cancelled;
            }
            tokio::select! {
                changed = receiver.changed() => {
                    if changed.is_err() {
                        if let Some(signal) = receiver.borrow().clone() {
                            return match signal {
                                FlightSignal::Shared(outcome) => FlightAwait::Shared(outcome),
                                FlightSignal::Cancelled => FlightAwait::Cancelled,
                                FlightSignal::Retry => FlightAwait::Retry,
                            };
                        }
                        return FlightAwait::Retry;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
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
    fn probe_cache_key_preserves_canonical_bytes() {
        let base_limits = limits();
        let headers = vec![("Authorization".to_string(), "Bearer A".to_string())];
        let key = probe_cache_key(&inputs("http://a/live.m3u8", &base_limits, &headers));
        assert_eq!(
            key.as_hex(),
            concat!(
                "8b9ecb23", "cef7f5ec", "a18646c5", "db8090fc", "42ff5462", "046f17ac", "f1fffaa2",
                "8c3dab8a"
            )
        );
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
    fn repeated_configure_while_disabled_does_not_bump_epoch() {
        let cache = ProbeCache::new();
        assert!(!cache.configure(true, 60, 16));
        assert!(cache.configure(false, 60, 16), "首次关闭清空并递增 epoch");
        let epoch = cache.epoch();
        assert!(
            !cache.configure(false, 60, 16),
            "已关闭时再次配置不重复递增 epoch"
        );
        assert_eq!(cache.epoch(), epoch);
        assert!(!cache.configure(true, 0, 16), "关闭状态下 ttl=0 不重复递增");
        assert_eq!(cache.epoch(), epoch);

        assert!(!cache.configure(true, 60, 16));
        assert!(
            cache.configure(true, 0, 16),
            "启用中转 ttl=0 清空并递增一次"
        );
        let epoch = cache.epoch();
        assert!(
            !cache.configure(true, 0, 16),
            "ttl=0 持续状态下再次配置不递增 epoch"
        );
        assert_eq!(cache.epoch(), epoch);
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

    fn flight_outcome(probe_group: &str, measured_at: i64, complete: bool) -> FlightOutcome {
        let mut measurement = cached_probe().measurement;
        measurement.complete = complete;
        FlightOutcome {
            measurement,
            measured_at,
            complete,
            probe_group: probe_group.to_string(),
        }
    }

    fn speed_required() -> Capabilities {
        Capabilities::required(ProbeMode::Speed, false)
    }

    fn join_leader(cache: &ProbeCache, key: ProbeCacheKey, now: Instant) -> FlightLeader {
        match cache.join_flight(key, speed_required(), false, now) {
            FlightTicket::Leader(leader) => leader,
            FlightTicket::Cached(_) => panic!("不应命中缓存"),
            FlightTicket::Waiter(_) => panic!("不应成为等待者"),
        }
    }

    fn join_waiter(cache: &ProbeCache, key: ProbeCacheKey, now: Instant) -> FlightWaiter {
        match cache.join_flight(key, speed_required(), false, now) {
            FlightTicket::Waiter(waiter) => waiter,
            FlightTicket::Cached(_) => panic!("不应命中缓存"),
            FlightTicket::Leader(_) => panic!("不应成为 leader"),
        }
    }

    #[tokio::test]
    async fn single_flight_merges_concurrent_same_key_into_one_probe() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let base_limits = limits();
        let key = key_for(1, &base_limits);
        let mut leader = None;
        let mut waiters = Vec::new();
        for _ in 0..8 {
            match cache.join_flight(key.clone(), speed_required(), false, now) {
                FlightTicket::Leader(item) => {
                    assert!(leader.is_none(), "同 key 只能有一个 Leader");
                    leader = Some(item);
                }
                FlightTicket::Waiter(waiter) => waiters.push(waiter),
                FlightTicket::Cached(_) => panic!("首次并发不得命中缓存"),
            }
        }
        let leader = leader.expect("Leader");
        assert_eq!(waiters.len(), 7);
        assert_eq!(cache.stats().single_flight_merged, 7);
        assert_eq!(cache.stats().entries, 0);

        let outcome = flight_outcome("g-shared", 100, true);
        assert!(cache.complete_flight(leader, outcome, now, true));
        let results = futures_util::future::join_all(
            waiters
                .into_iter()
                .map(|waiter| cache.wait_flight(waiter, CancelFlag::new())),
        )
        .await;
        assert_eq!(results.len(), 7);
        for awaited in results {
            match awaited {
                FlightAwait::Shared(shared) => {
                    assert_eq!(shared.probe_group, "g-shared");
                    assert_eq!(shared.measured_at, 100);
                    assert!(shared.complete);
                }
                _ => panic!("等待者应共享真实结果"),
            }
        }
        let stats = cache.stats();
        assert_eq!(stats.single_flight_merged, 7);
        assert_eq!(stats.entries, 1);
    }

    #[tokio::test]
    async fn cached_entry_serves_after_completion() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let key = key_for(2, &limits());
        let leader = join_leader(&cache, key.clone(), now);
        let outcome = flight_outcome("g-cached", 77, true);
        let expected_measurement = outcome.measurement.clone();
        assert!(cache.complete_flight(leader, outcome, now, true));

        match cache.join_flight(key, speed_required(), false, now) {
            FlightTicket::Cached(probe) => {
                assert_eq!(probe.measured_at, 77);
                assert_eq!(probe.measurement, expected_measurement);
                assert!(probe.complete);
                assert!(probe.capabilities.covers(speed_required()));
            }
            FlightTicket::Leader(_) => panic!("完成后不得再次成为 Leader"),
            FlightTicket::Waiter(_) => panic!("完成后不得成为等待者"),
        }
        let stats = cache.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.hits, 1);
    }

    #[tokio::test]
    async fn probe_error_is_shared_but_not_cached() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let key = key_for(3, &limits());
        let leader = join_leader(&cache, key.clone(), now);
        let waiter = join_waiter(&cache, key.clone(), now);
        let mut outcome = flight_outcome("g-error", 50, false);
        outcome.measurement.probe_error = true;
        outcome.measurement.reachable = true;
        assert!(!cache.complete_flight(leader, outcome, now, false));

        match cache.wait_flight(waiter, CancelFlag::new()).await {
            FlightAwait::Shared(shared) => {
                assert_eq!(shared.probe_group, "g-error");
                assert!(!shared.complete);
                assert!(shared.measurement.probe_error);
            }
            _ => panic!("探测错误也应共享给等待者"),
        }
        assert_eq!(cache.stats().entries, 0);
        match cache.join_flight(key.clone(), speed_required(), false, now) {
            FlightTicket::Leader(_) => {}
            _ => panic!("未缓存时应重新成为 Leader"),
        }
    }

    #[tokio::test]
    async fn incomplete_measurement_is_not_cached_or_shared_as_complete() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let key = key_for(4, &limits());
        let leader = join_leader(&cache, key.clone(), now);
        let waiter = join_waiter(&cache, key.clone(), now);
        let outcome = flight_outcome("g-incomplete", 60, false);
        assert!(!cache.complete_flight(leader, outcome, now, false));

        match cache.wait_flight(waiter, CancelFlag::new()).await {
            FlightAwait::Shared(shared) => {
                assert_eq!(shared.probe_group, "g-incomplete");
                assert!(!shared.complete);
                assert!(!shared.measurement.complete);
            }
            _ => panic!("不完整结果仍共享真实探测"),
        }
        assert_eq!(cache.stats().entries, 0);
        match cache.join_flight(key.clone(), speed_required(), false, now) {
            FlightTicket::Leader(_) => {}
            _ => panic!("不完整测量不得入缓存"),
        }
    }

    #[tokio::test]
    async fn waiter_cancel_does_not_block_leader() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let key = key_for(5, &limits());
        let leader = join_leader(&cache, key.clone(), now);
        let waiter = join_waiter(&cache, key.clone(), now);
        let cancel = CancelFlag::new();
        cancel.cancel();
        assert!(matches!(
            cache.wait_flight(waiter, cancel).await,
            FlightAwait::Cancelled
        ));

        let outcome = flight_outcome("g-leader", 80, true);
        assert!(cache.complete_flight(leader, outcome, now, true));
        assert_eq!(cache.stats().entries, 1);
    }

    #[tokio::test]
    async fn leader_abort_promotes_one_waiter() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let key = key_for(6, &limits());
        let leader = join_leader(&cache, key.clone(), now);
        let waiters: Vec<_> = (0..3)
            .map(|_| join_waiter(&cache, key.clone(), now))
            .collect();
        let pending = futures_util::future::join_all(
            waiters
                .into_iter()
                .map(|waiter| cache.wait_flight(waiter, CancelFlag::new())),
        );
        cache.abort_flight(leader);
        for awaited in pending.await {
            assert!(
                matches!(awaited, FlightAwait::Retry),
                "abort 后等待者应 Retry"
            );
        }

        let mut new_leader = None;
        let mut new_waiters = Vec::new();
        for _ in 0..3 {
            match cache.join_flight(key.clone(), speed_required(), false, now) {
                FlightTicket::Leader(item) => {
                    assert!(new_leader.is_none(), "重新加入时只能有一个 Leader");
                    new_leader = Some(item);
                }
                FlightTicket::Waiter(item) => new_waiters.push(item),
                FlightTicket::Cached(_) => panic!("abort 不得写缓存"),
            }
        }
        assert_eq!(new_waiters.len(), 2);
        let new_leader = new_leader.expect("新 Leader");
        let outcome = flight_outcome("g-new", 81, true);
        assert!(cache.complete_flight(new_leader, outcome, now, true));
        let results = futures_util::future::join_all(
            new_waiters
                .into_iter()
                .map(|waiter| cache.wait_flight(waiter, CancelFlag::new())),
        )
        .await;
        for awaited in results {
            match awaited {
                FlightAwait::Shared(shared) => assert_eq!(shared.probe_group, "g-new"),
                _ => panic!("新 Leader 完成后应全部 Shared"),
            }
        }
    }

    #[tokio::test]
    async fn epoch_bump_invalidates_inflight_and_waiters() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let key = key_for(7, &limits());
        let leader = join_leader(&cache, key.clone(), now);
        let waiter = join_waiter(&cache, key.clone(), now);
        let waiter_future = cache.wait_flight(waiter, CancelFlag::new());

        cache.clear_and_bump_epoch();
        let stale = flight_outcome("g-stale", 90, true);
        assert!(!cache.complete_flight(leader, stale, now, true));
        assert!(matches!(waiter_future.await, FlightAwait::Cancelled));
        assert_eq!(cache.stats().entries, 0);
        match cache.join_flight(key, speed_required(), false, now) {
            FlightTicket::Leader(_) => {}
            _ => panic!("epoch 递增后新请求应成为 Leader"),
        }
    }

    #[tokio::test]
    async fn bypass_skips_cache_read_and_wait_and_writes_cache_after() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let key = key_for(8, &limits());
        let original_leader = join_leader(&cache, key.clone(), now);
        let original_waiter = join_waiter(&cache, key.clone(), now);
        let mut old = cached_probe();
        old.measured_at = 10;
        assert!(cache.put(key.clone(), old, now, cache.epoch()));
        let before = cache.stats();
        assert_eq!(before.entries, 1);
        assert_eq!(before.single_flight_merged, 1);

        let bypass_leader = match cache.join_flight(key.clone(), speed_required(), true, now) {
            FlightTicket::Leader(leader) => leader,
            _ => panic!("bypass 必须直接返回 Leader"),
        };
        let joined = cache.stats();
        assert_eq!(joined.bypassed, before.bypassed + 1);
        assert_eq!(joined.single_flight_merged, before.single_flight_merged);
        assert_eq!(joined.hits, before.hits);
        assert_eq!(joined.misses, before.misses);

        let outcome = flight_outcome("g-bypass", 200, true);
        assert!(cache.complete_flight(bypass_leader, outcome, now, true));
        match cache.get(&key, now, cache.epoch()) {
            CacheLookup::Hit(probe) => assert_eq!(probe.measured_at, 200, "完成后刷新该 key"),
            _ => panic!("bypass 完成后应写入缓存"),
        }
        assert_eq!(
            cache.stats().single_flight_merged,
            before.single_flight_merged
        );
        assert_eq!(cache.stats().bypassed, before.bypassed + 1);

        cache.abort_flight(original_leader);
        assert!(matches!(
            cache.wait_flight(original_waiter, CancelFlag::new()).await,
            FlightAwait::Retry
        ));
    }

    #[test]
    fn put_sanitizes_error_text_before_storing() {
        let cache = ProbeCache::new();
        cache.configure(true, 60, 16);
        let now = Instant::now();
        let key = key_for(9, &limits());
        let mut probe = cached_probe();
        probe.measurement.error = Some("连接失败 http://user:pass@host/private/secret".into());
        assert!(cache.put(key.clone(), probe, now, cache.epoch()));
        match cache.get(&key, now, cache.epoch()) {
            CacheLookup::Hit(probe) => {
                let error = probe.measurement.error.expect("错误摘要");
                assert!(error.contains("连接失败"));
                assert!(!error.contains("http://"));
                assert!(!error.contains("private"));
                assert!(!error.contains("secret"));
            }
            _ => panic!("缓存条目应命中"),
        }
    }
}
