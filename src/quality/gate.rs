//! 同步门控：目标选择、判定与计划过滤。

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    config::model::{Config, PlaylistSource, ProxyCfg},
    http::routes::stream as stream_headers,
    quality::{
        admission::{candidate_rules, url_hash_hex, Candidate, CandidateScope, ProbeSignature},
        cache::{self, CacheKeyBuilder},
        identity::{encode_length_prefixed, sha256_hex},
        probe::{clean_url, probe, ProbeGates, ProbeLimits, ProbeMode, ProbeOutput},
        rules::{effective_rules, evaluate, EffectiveRules, Measurement, Reason, Verdict},
        schedule::{probe_limits, required_probe_mode, run_limit},
        store::QualityResult,
    },
    state::AppState,
    subscription::Plan,
};

/// 安全阀参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Guard {
    pub enabled: bool,
    pub max_remove_ratio: f64,
    pub min_remove_count: usize,
    /// 本轮可移出的同步频道总数。用于小源自适应阈值。
    pub base_channels: usize,
}

impl Default for Guard {
    fn default() -> Self {
        Self {
            enabled: false,
            max_remove_ratio: 0.5,
            min_remove_count: 10,
            base_channels: 0,
        }
    }
}

impl Guard {
    /// 数量阈值。小源全部可移出频道都失败时按 30% 降低，但不少于 1。
    pub(crate) fn effective_min_remove_count(&self, removals: usize) -> usize {
        if self.base_channels < 3 || removals < self.base_channels {
            return self.min_remove_count;
        }
        let adaptive = self.base_channels.saturating_mul(3).div_ceil(10).max(1);
        self.min_remove_count.min(adaptive)
    }
}

/// 门控选中的目标。
#[derive(Debug, Clone, Default)]
pub struct GateTargets {
    pub url_changed: Vec<Candidate>,
    pub new: Vec<Candidate>,
    /// 本轮全部新候选的稳定键，包含被截断的部分。
    pub new_all: Vec<String>,
    /// 规则关闭、无需探测的候选。
    pub kept: Vec<Candidate>,
    pub cursor_after: Option<String>,
    pub truncated: bool,
    pub remaining: usize,
}

/// 本轮统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateStats {
    pub tested: usize,
    pub admitted: usize,
    pub rejected: usize,
    pub removed: usize,
    pub source_removed: usize,
}

/// 一个候选的探测结果。
#[derive(Debug, Clone)]
pub struct CandidateOutcome {
    pub candidate: Candidate,
    pub measurement: Measurement,
    pub verdict: Verdict,
    pub bytes: u64,
    pub duration_ms: u64,
    pub ffprobe_skipped: bool,
}

/// 已解析、已计算的探测准备工作。
#[derive(Debug, Clone)]
pub(crate) struct PreparedProbe {
    pub probe_url: String,
    pub resolver_fingerprint: String,
    pub mode: ProbeMode,
    pub ffprobe_executed: bool,
    pub ffprobe_skipped: bool,
    pub host_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub proxy: Option<ProxyCfg>,
    pub limits: ProbeLimits,
    /// 解析脚本失败时记录错误文本；真实探测阶段直接产出探测错误。
    pub resolve_error: Option<String>,
}

/// 门控结果。
#[derive(Debug, Clone)]
pub enum GateOutcome {
    Apply {
        plan: Plan,
        results: Vec<QualityResult>,
        stats: GateStats,
        cursor: Option<String>,
        truncated: bool,
        remaining: usize,
    },
    Paused {
        reason: String,
        results: Vec<QualityResult>,
        stats: GateStats,
    },
}

/// 选出本轮门控目标。
pub fn select_targets(
    config: &Config,
    source: &PlaylistSource,
    plan: &Plan,
    cursor: Option<&str>,
    max_new: usize,
) -> GateTargets {
    let mut url_changed = Vec::new();
    let mut new = Vec::new();
    let mut kept = Vec::new();

    let paired = crate::subscription::pair_source_channels(config, &source.id, plan);
    for (planned, existing) in plan.channels.iter().zip(paired.iter()) {
        let existing = *existing;
        let planned_group = plan
            .groups
            .iter()
            .find(|group| group.target == planned.target);
        let target = planned_group.and_then(|group| {
            crate::subscription::find_target_group(&config.groups, source, group)
                .map(|index| &config.groups[index])
        });
        let mut rules = candidate_rules(config, source, existing, target);
        let is_url_change = existing
            .is_some_and(|(_, channel)| url_hash_hex(&channel.url) != url_hash_hex(&planned.url));
        // 地址变化时，源频道层要按新地址判定。旧地址的免检不得压掉新地址探测。
        if is_url_change {
            if let Some((group, channel)) = existing {
                let mut next = channel.clone();
                next.url = planned.url.clone();
                rules = candidate_rules(config, source, Some((group, &next)), target);
            }
        }
        // 新候选没有物化频道。用计划键做完整分层判定，避免合成频道漏掉
        // 源频道 / 源分组的显式「参与检测」。
        if existing.is_none() {
            rules.enabled = config.quality.enabled
                && crate::quality::exempt::candidate(
                    source,
                    target,
                    &planned.source_group,
                    &planned.rule_key,
                    &planned.url,
                )
                .is_none();
        }
        let gid = existing
            .map(|(group, _)| group.id.clone())
            .unwrap_or_default();
        let cid = existing
            .map(|(_, channel)| channel.id.clone())
            .unwrap_or_default();
        let proxy = existing
            .and_then(|(group, channel)| config.proxy_for(&group.id, &channel.id))
            .or_else(|| target.and_then(|group| group.proxy.as_ref()))
            .or(source.proxy.as_ref())
            .cloned();
        let header_group = existing.map(|(group, _)| group).or(target);
        let channel_agent =
            existing.and_then(|(_, channel)| stream_headers::user_agent(&channel.extra));
        let headers = match header_group {
            Some(group) => stream_headers::merge_upstream_headers(
                &group.headers,
                stream_headers::user_agent(&group.extra),
                &planned.headers,
                channel_agent,
            ),
            None => header_pairs(&planned.headers),
        };
        let candidate = Candidate {
            key: planned.key.clone(),
            scope: CandidateScope::Sync,
            source_id: source.id.clone(),
            source_key: planned.key.clone(),
            gid,
            cid,
            name: planned.name.clone(),
            target_group: planned_group
                .map(|group| group.name.clone())
                .unwrap_or_default(),
            source_name: planned.source_name.clone(),
            source_group: planned.source_group.clone(),
            tvg_id: planned.tvg_id.clone().unwrap_or_default(),
            url: planned.url.clone(),
            existing_url: existing.map(|(_, channel)| channel.url.clone()),
            headers,
            proxy,
            rules,
            url_hash: url_hash_hex(&planned.url),
            is_url_change,
            sync_follow: existing.is_none_or(|(_, channel)| channel.sync_follow),
            offline_on_fail: existing
                .is_some_and(|(group, channel)| config.offline_on_fail_for(&group.id, &channel.id)),
            interval_secs: config.quality.interval_hours.saturating_mul(3_600),
            previous_first_fail_at: None,
        };

        if !candidate.rules.enabled {
            kept.push(candidate);
        } else if existing.is_some_and(|(_, channel)| !channel.sync_follow) {
            // 固定频道不跟随上游字段，apply 不会更新或删除它。
            // 探测与移出只会产生无法执行的结果，并污染安全阀统计。
            kept.push(candidate);
        } else if is_url_change {
            url_changed.push(candidate);
        } else if existing.is_none() {
            new.push(candidate);
        }
    }

    new.sort_by(|left, right| left.key.cmp(&right.key));
    let new_all = new.iter().map(|item| item.key.clone()).collect();
    let start = cursor
        .and_then(|cursor| new.iter().position(|item| item.key.as_str() > cursor))
        .unwrap_or(0);
    let end = if max_new == 0 {
        new.len()
    } else {
        start.saturating_add(max_new).min(new.len())
    };
    let truncated = end < new.len();
    let remaining = new.len().saturating_sub(end);
    let cursor_after = truncated.then(|| new[end - 1].key.clone());
    let new = new[start..end].to_vec();

    GateTargets {
        url_changed,
        new,
        new_all,
        kept,
        cursor_after,
        truncated,
        remaining,
    }
}

/// 应用门控判定。
pub fn decide(
    plan: Plan,
    targets: &GateTargets,
    outcomes: &[CandidateOutcome],
    guard: &Guard,
    probe: &ProbeSignature,
) -> GateOutcome {
    let by_key: HashMap<&str, &CandidateOutcome> = outcomes
        .iter()
        .map(|outcome| (outcome.candidate.key.as_str(), outcome))
        .collect();
    let now = crate::schedule::now_epoch();
    let probe_error = targets.url_changed.iter().any(|candidate| {
        by_key
            .get(candidate.key.as_str())
            .is_some_and(|outcome| outcome.verdict.reason == Reason::ProbeError)
    });
    if probe_error {
        let results = outcomes
            .iter()
            .map(|outcome| {
                let action = if outcome.verdict.ok {
                    "held"
                } else {
                    "removal_paused"
                };
                result_for(&outcome.candidate, outcome, action, now, probe)
            })
            .collect();
        return GateOutcome::Paused {
            reason: "probe_error".into(),
            results,
            stats: stats_for(outcomes, targets),
        };
    }

    let removals = targets
        .url_changed
        .iter()
        .filter(|candidate| {
            by_key
                .get(candidate.key.as_str())
                .is_some_and(|outcome| !outcome.verdict.ok)
        })
        .count();
    let tested = outcomes
        .iter()
        .filter(|outcome| !matches!(outcome.verdict.reason, Reason::ProbeError | Reason::Unknown))
        .count();
    if guard_trips(guard, tested, removals) {
        let results = outcomes
            .iter()
            .map(|outcome| {
                let action = if outcome.verdict.ok {
                    "held"
                } else {
                    "removal_paused"
                };
                result_for(&outcome.candidate, outcome, action, now, probe)
            })
            .collect();
        return GateOutcome::Paused {
            reason: "guard".into(),
            results,
            stats: stats_for(outcomes, targets),
        };
    }

    let mut keep: HashSet<String> = plan
        .channels
        .iter()
        .map(|channel| channel.key.clone())
        .collect();
    for candidate in &targets.new {
        let failed = by_key
            .get(candidate.key.as_str())
            .is_some_and(|outcome| !outcome.verdict.ok);
        if failed || !by_key.contains_key(candidate.key.as_str()) {
            keep.remove(&candidate.key);
        }
    }
    for key in &targets.new_all {
        let selected = targets.new.iter().any(|candidate| &candidate.key == key);
        let kept = targets.kept.iter().any(|candidate| &candidate.key == key);
        if !selected && !kept {
            keep.remove(key);
        }
    }
    for candidate in &targets.url_changed {
        if by_key
            .get(candidate.key.as_str())
            .is_some_and(|outcome| !outcome.verdict.ok)
        {
            keep.remove(&candidate.key);
        }
    }

    let mut results = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        let action = if outcome.candidate.is_url_change {
            if outcome.verdict.ok {
                "admitted"
            } else {
                "removed"
            }
        } else if outcome.verdict.ok {
            "admitted"
        } else {
            "rejected"
        };
        results.push(result_for(&outcome.candidate, outcome, action, now, probe));
    }

    GateOutcome::Apply {
        plan: plan.retain_keys(&keep),
        results,
        stats: stats_for(outcomes, targets),
        cursor: targets.cursor_after.clone(),
        truncated: targets.truncated,
        remaining: targets.remaining,
    }
}

fn guard_trips(guard: &Guard, tested: usize, removals: usize) -> bool {
    guard.enabled
        && tested > 0
        && removals >= guard.effective_min_remove_count(removals)
        && removals as f64 / tested as f64 >= guard.max_remove_ratio
}

fn stats_for(outcomes: &[CandidateOutcome], targets: &GateTargets) -> GateStats {
    GateStats {
        tested: outcomes.len(),
        admitted: outcomes.iter().filter(|outcome| outcome.verdict.ok).count(),
        rejected: outcomes
            .iter()
            .filter(|outcome| !outcome.candidate.is_url_change && !outcome.verdict.ok)
            .count(),
        removed: targets
            .url_changed
            .iter()
            .filter(|candidate| {
                outcomes.iter().any(|outcome| {
                    outcome.candidate.key == candidate.key
                        && !outcome.verdict.ok
                        && outcome.verdict.reason != Reason::ProbeError
                })
            })
            .count(),
        source_removed: 0,
    }
}

/// 给同步结果填入源代次。手动结果保持 0。
fn fill_source_generation(mut outcome: GateOutcome, source_generation: u64) -> GateOutcome {
    match &mut outcome {
        GateOutcome::Apply { results, .. } | GateOutcome::Paused { results, .. } => {
            for result in results.iter_mut() {
                if result.scope == "sync" {
                    result.source_generation = source_generation;
                }
            }
        }
    }
    outcome
}

fn result_for(
    candidate: &Candidate,
    outcome: &CandidateOutcome,
    action: &str,
    now: i64,
    probe: &ProbeSignature,
) -> QualityResult {
    let measurement = &outcome.measurement;
    QualityResult {
        key: format!("sync:{}:{}", candidate.source_id, candidate.source_key),
        scope: "sync".into(),
        source_id: candidate.source_id.clone(),
        source_key: candidate.source_key.clone(),
        gid: candidate.gid.clone(),
        cid: candidate.cid.clone(),
        name: candidate.name.clone(),
        target_group: candidate.target_group.clone(),
        url_hash: candidate.url_hash.clone(),
        action: action.into(),
        reason: outcome.verdict.reason.as_str().into(),
        ok: outcome.verdict.ok,
        delay_ms: measurement.delay_ms,
        speed_kib: measurement
            .speed_mib
            .map(|speed| (speed * 1024.0).clamp(0.0, u32::MAX as f64) as u32),
        width: measurement.width,
        height: measurement.height,
        http_status: measurement.http_status,
        checked_at: now,
        next_check_at: if action == "admitted" {
            now.saturating_add(candidate.interval_secs as i64)
        } else {
            0
        },
        first_fail_at: if outcome.verdict.ok {
            None
        } else {
            candidate.previous_first_fail_at.or(Some(now))
        },
        rule_hash: crate::quality::admission::rule_hash(&candidate.rules, probe),
        run_id: String::new(),
        updated_at_ms: 0,
        url: candidate.url.clone(),
        measured_at: now,
        cached: false,
        source_generation: 0,
        attempts: 0,
        guard_scope: "source".into(),
        source_name: candidate.source_name.clone(),
        source_group: candidate.source_group.clone(),
        tvg_id: candidate.tvg_id.clone(),
    }
}

fn header_pairs(headers: &[serde_json::Value]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|value| {
            let table = value.as_object()?;
            let name = table.get("name")?.as_str()?.trim();
            let value = table.get("value")?.as_str()?.trim();
            (!name.is_empty()).then(|| (name.to_string(), value.to_string()))
        })
        .collect()
}

/// 单轮测量缓存。按 URL 哈希去重；可选按 Host 共享速率与延迟。
#[derive(Debug, Default)]
pub struct RunMemo {
    by_url: HashMap<u64, Measurement>,
    by_host: HashMap<String, Measurement>,
    host_measured_at: HashMap<String, i64>,
    ffprobe_skipped: HashMap<u64, bool>,
}

impl RunMemo {
    pub fn get(&self, url_hash: u64) -> Option<&Measurement> {
        self.by_url.get(&url_hash)
    }

    pub fn get_host(&self, host_key: &str) -> Option<&Measurement> {
        self.by_host.get(host_key)
    }

    /// Host 条目及其原始测量时间。只有可复用的成功测速条目才返回。
    pub(crate) fn host_entry(&self, host_key: &str) -> Option<(&Measurement, i64)> {
        let measurement = self.by_host.get(host_key)?;
        if !measurement.reachable || measurement.probe_error || measurement.speed_mib.is_none() {
            return None;
        }
        Some((
            measurement,
            self.host_measured_at.get(host_key).copied().unwrap_or(0),
        ))
    }

    pub(crate) fn insert_host(
        &mut self,
        host_key: String,
        measurement: Measurement,
        measured_at: i64,
    ) {
        if !measurement.reachable || measurement.probe_error || measurement.speed_mib.is_none() {
            return;
        }
        self.host_measured_at
            .entry(host_key.clone())
            .or_insert(measured_at);
        self.by_host.entry(host_key).or_insert(measurement);
    }

    pub fn insert(
        &mut self,
        url_hash: u64,
        host_key: Option<&str>,
        measurement: Measurement,
        host_cache: bool,
    ) {
        self.insert_with_skip(url_hash, host_key, measurement, 0, host_cache, false);
    }

    pub fn insert_with_skip(
        &mut self,
        url_hash: u64,
        host_key: Option<&str>,
        measurement: Measurement,
        measured_at: i64,
        host_cache: bool,
        ffprobe_skipped: bool,
    ) {
        self.by_url
            .entry(url_hash)
            .or_insert_with(|| measurement.clone());
        self.ffprobe_skipped
            .entry(url_hash)
            .or_insert(ffprobe_skipped);
        if host_cache {
            if let Some(host_key) = host_key {
                self.insert_host(host_key.to_string(), measurement, measured_at);
            }
        }
    }

    fn ffprobe_skipped(&self, url_hash: u64) -> bool {
        self.ffprobe_skipped
            .get(&url_hash)
            .copied()
            .unwrap_or(false)
    }
}

/// 门控墙钟是否耗尽。0 表示不限制。
pub fn gate_expired(started: Instant, budget_secs: u64) -> bool {
    budget_secs > 0 && started.elapsed() >= Duration::from_secs(budget_secs)
}

/// 门控进度写入间隔。每 N 个候选更新一次源状态。
const GATE_PROGRESS_EVERY: usize = 8;

/// 源仍启用且存在。停用源会中止本轮门控探测。
fn gate_source_active(state: &AppState, source_id: &str) -> bool {
    state
        .snapshot()
        .playlist
        .sources
        .iter()
        .any(|source| source.id == source_id && source.enabled)
}

fn report_gate_progress(state: &AppState, source_id: &str, tested: usize, remaining: usize) {
    state.sources.update_status(source_id, |status| {
        status.gate_phase = "gating".into();
        status.gate_tested = tested;
        status.gate_remaining = remaining;
        status.gate_paused = false;
    });
}

fn cancelled_outcome(outcomes: &[CandidateOutcome], targets: &GateTargets) -> GateOutcome {
    GateOutcome::Paused {
        reason: "cancelled".into(),
        results: Vec::new(),
        stats: stats_for(outcomes, targets),
    }
}

/// 探测计划中的新候选与 URL 变化频道，并应用门控判定。
pub async fn filter_plan(
    state: &Arc<AppState>,
    config: &Config,
    source: &PlaylistSource,
    plan: Plan,
) -> GateOutcome {
    if !source.enabled {
        return GateOutcome::Paused {
            reason: "cancelled".into(),
            results: Vec::new(),
            stats: GateStats::default(),
        };
    }
    if !config.quality.enabled {
        return GateOutcome::Apply {
            plan,
            results: Vec::new(),
            stats: GateStats::default(),
            cursor: None,
            truncated: false,
            remaining: 0,
        };
    }
    let source_generation = state.task_store.source_generation_for(&source.id);

    let cursor = state
        .sources
        .statuses()
        .get(&source.id)
        .map(|status| status.gate_cursor.clone())
        .filter(|cursor| !cursor.is_empty());
    // 整轮只检测一次 ffprobe 可用性。
    let probe = ProbeSignature::from_config(config, state.ffprobe_ready().await);
    let gates = ProbeGates {
        capture_semaphore: Arc::new(tokio::sync::Semaphore::new(
            crate::quality::probe::capture_permits(
                1,
                (config.quality.ffprobe_sample_kb as usize).saturating_mul(1024),
            ),
        )),
        ffprobe_semaphore: state.ffprobe_pool.load_full(),
        ffprobe_counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        max_ffprobe_per_run: config.quality.max_ffprobe_per_run,
    };
    let max_new = run_limit(
        config.quality.budget_mb_per_run,
        8.0,
        config.quality.max_channels_per_run,
    );
    let mut targets = select_targets(config, source, &plan, cursor.as_deref(), max_new);
    let guard = Guard {
        enabled: config.quality.guard_enabled,
        max_remove_ratio: config.quality.max_remove_ratio,
        min_remove_count: usize::try_from(config.quality.min_remove_count).unwrap_or(usize::MAX),
        base_channels: config
            .groups
            .iter()
            .flat_map(|group| {
                group
                    .channels
                    .iter()
                    .filter(|channel| channel.source_id == source.id && channel.sync_follow)
                    .filter(|channel| effective_rules(config, group, channel).enabled)
            })
            .count(),
    };
    let started = Instant::now();
    let budget_secs = config.quality.gate_time_budget_secs;
    let memo = std::sync::Mutex::new(RunMemo::default());
    let mut outcomes = Vec::new();
    let probe_total = targets.url_changed.len() + targets.new.len();
    report_gate_progress(state, &source.id, 0, probe_total);

    for candidate in &targets.url_changed {
        if outcomes.len() % GATE_PROGRESS_EVERY == 0 {
            if !gate_source_active(state, &source.id) {
                return cancelled_outcome(&outcomes, &targets);
            }
            report_gate_progress(
                state,
                &source.id,
                outcomes.len(),
                probe_total.saturating_sub(outcomes.len()),
            );
        }
        if gate_expired(started, budget_secs) {
            return fill_source_generation(
                paused_outcome("budget", &outcomes, &targets, &probe),
                source_generation,
            );
        }
        let mut candidate = candidate.clone();
        candidate.previous_first_fail_at = previous_first_fail(state, &candidate);
        let outcome = probe_candidate(state, config, &candidate, &memo, false, &gates).await;
        let probe_error = outcome.measurement.probe_error;
        outcomes.push(outcome);
        if probe_error {
            return fill_source_generation(
                decide(plan, &targets, &outcomes, &guard, &probe),
                source_generation,
            );
        }
    }

    let mut processed = 0usize;
    for candidate in targets.new.clone() {
        if outcomes.len() % GATE_PROGRESS_EVERY == 0 {
            if !gate_source_active(state, &source.id) {
                return cancelled_outcome(&outcomes, &targets);
            }
            report_gate_progress(
                state,
                &source.id,
                outcomes.len(),
                probe_total.saturating_sub(outcomes.len()),
            );
        }
        if gate_expired(started, budget_secs) {
            break;
        }
        let mut candidate = candidate;
        candidate.previous_first_fail_at = previous_first_fail(state, &candidate);
        let outcome = probe_candidate(state, config, &candidate, &memo, false, &gates).await;
        outcomes.push(outcome);
        processed += 1;
    }
    if processed < targets.new.len() {
        targets.truncated = true;
        let start = cursor
            .as_deref()
            .and_then(|cursor| targets.new_all.iter().position(|key| key.as_str() > cursor))
            .unwrap_or(0);
        targets.remaining = targets
            .new_all
            .len()
            .saturating_sub(start)
            .saturating_sub(processed);
        targets.cursor_after = processed
            .checked_sub(1)
            .map(|index| targets.new[index].key.clone());
        targets.new.truncate(processed);
    }

    fill_source_generation(
        decide(plan, &targets, &outcomes, &guard, &probe),
        source_generation,
    )
}

fn previous_first_fail(state: &AppState, candidate: &Candidate) -> Option<i64> {
    state
        .quality_store
        .get(&sync_key(candidate))
        .ok()
        .flatten()
        .and_then(|result| result.first_fail_at)
}

/// 单轮测量缓存的键。探测档位、代理、请求头与分辨率上限都会改变测量结果。
fn memo_fingerprint(url: &str, candidate: &Candidate, mode: ProbeMode) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    let rank = match mode {
        ProbeMode::Reachability => 0u8,
        ProbeMode::Playlist => 1,
        ProbeMode::Speed => 2,
        ProbeMode::Full => 3,
    };
    rank.hash(&mut hasher);
    candidate.headers.hash(&mut hasher);
    candidate.rules.max_resolution_px.hash(&mut hasher);
    if let Some(proxy) = &candidate.proxy {
        proxy.kind.hash(&mut hasher);
        proxy.addr.hash(&mut hasher);
        proxy.user.hash(&mut hasher);
        proxy.pass.hash(&mut hasher);
    }
    hasher.finish()
}

/// Host 缓存 key 的域分隔与版本前缀。
const HOST_CACHE_KEY_DOMAIN: &str = "quality-host-cache:v1";

/// Host 缓存键。输入 origin（scheme/host/port）、URL 鉴权身份、实际档位、
/// 分辨率上限、全部探测限制（不含 `ffprobe_path`）、规范化请求头与代理身份。
///
/// 鉴权字段逐项长度前缀编码，不记录也不输出原始值。
fn host_cache_key(candidate: &Candidate, prepared: &PreparedProbe) -> Option<String> {
    let parsed = url::Url::parse(&prepared.probe_url).ok()?;
    let host = parsed.host_str()?;
    let mut builder = CacheKeyBuilder::new(HOST_CACHE_KEY_DOMAIN);
    builder.push(parsed.scheme());
    builder.push(host);
    builder.push(parsed.port_or_known_default().unwrap_or(0).to_be_bytes());
    builder.push(parsed.username());
    builder.push(parsed.password().unwrap_or(""));
    cache::push_probe_mode(&mut builder, prepared.mode);
    cache::push_max_resolution_px(&mut builder, candidate.rules.max_resolution_px);
    cache::push_probe_limits(&mut builder, &prepared.limits);
    cache::push_normalized_headers(&mut builder, &prepared.headers);
    builder.push(proxy_identity(prepared.proxy.as_ref()).into_bytes());
    Some(builder.finish())
}

/// 从运行内 Host 表取可复用条目。`host_cache=false` 不读取 Host 条目。
pub(crate) fn host_reuse_entry(
    memo: &RunMemo,
    candidate: &Candidate,
    prepared: &PreparedProbe,
    ffprobe: bool,
    dash_fallback: bool,
) -> Option<(String, Measurement, i64)> {
    if !should_use_host_cache(candidate, prepared.mode, ffprobe, dash_fallback) {
        return None;
    }
    let key = prepared.host_key.as_deref()?;
    let (measurement, measured_at) = memo.host_entry(key)?;
    Some((key.to_string(), measurement.clone(), measured_at))
}

/// Full 档启用 ffprobe 时，Host 缓存会跳过逐频道分辨率识别，因此必须停用。
pub(crate) fn should_use_host_cache(
    candidate: &Candidate,
    mode: ProbeMode,
    ffprobe: bool,
    dash_fallback: bool,
) -> bool {
    candidate.rules.host_cache && !dash_fallback && !(mode == ProbeMode::Full && ffprobe)
}

/// Host 缓存命中时只复用速率与延迟。可达性仍逐频道探测。
pub(crate) fn host_cache_probe_mode(rules: &EffectiveRules) -> ProbeMode {
    if rules.min_resolution_px.is_some()
        || rules.max_resolution_px.is_some()
        || !rules.resolution_speed_map.is_empty()
    {
        ProbeMode::Playlist
    } else {
        ProbeMode::Reachability
    }
}

pub(crate) fn merge_host_measurement(
    mut current: Measurement,
    cached: &Measurement,
) -> Measurement {
    if current.reachable && !current.probe_error {
        if current.speed_mib.is_none() {
            current.speed_mib = cached.speed_mib;
        }
        if current.delay_ms.is_none() {
            current.delay_ms = cached.delay_ms;
        }
    }
    current
}

/// Host 条目有值的速率与延迟按复用值合并；轻探测只提供可达性、清单结构与错误。
pub(crate) fn reuse_host_measurement(
    mut current: Measurement,
    cached: &Measurement,
) -> Measurement {
    if cached.speed_mib.is_some() {
        current.speed_mib = None;
    }
    if cached.delay_ms.is_some() {
        current.delay_ms = None;
    }
    merge_host_measurement(current, cached)
}

async fn resolved_probe_url(
    state: &Arc<AppState>,
    config: &Config,
    candidate: &Candidate,
) -> anyhow::Result<Option<String>> {
    let Some(group) = config.group(&candidate.gid) else {
        return Ok(None);
    };
    let Some(channel) = group
        .channels
        .iter()
        .find(|channel| channel.id == candidate.cid)
    else {
        return Ok(None);
    };
    let url = crate::resolver::resolve(state, &candidate.gid, &candidate.cid, channel).await?;
    Ok(url.filter(|url| !url.trim().is_empty()))
}

pub(crate) fn reachability_only_verdict(measurement: &Measurement) -> Verdict {
    if measurement.probe_error {
        Verdict {
            ok: false,
            reachable: measurement.reachable,
            reason: Reason::ProbeError,
        }
    } else if !measurement.reachable {
        Verdict {
            ok: false,
            reachable: false,
            reason: Reason::Unreachable,
        }
    } else {
        Verdict {
            ok: true,
            reachable: true,
            reason: Reason::Pass,
        }
    }
}

pub(crate) fn dash_url_change(candidate: &Candidate, config: &Config) -> bool {
    candidate.is_url_change
        && crate::config::model::is_dash_url(&candidate.url)
        && required_probe_mode(config, &candidate.rules) != ProbeMode::Reachability
}

/// 解析器配置对应的指纹：脚本、参数与配置 URL。
fn resolver_fingerprint(
    setting: Option<&crate::resolver::Setting>,
    configured_url: &str,
) -> String {
    let script = setting.map(|setting| setting.script.as_str()).unwrap_or("");
    let arg = setting.map(|setting| setting.arg.as_str()).unwrap_or("");
    let mut payload = b"quality-resolver:v1".to_vec();
    payload.extend_from_slice(&encode_length_prefixed(&[
        script.as_bytes(),
        arg.as_bytes(),
        configured_url.as_bytes(),
    ]));
    sha256_hex(&payload)
}

fn candidate_resolver_setting(
    config: &Config,
    candidate: &Candidate,
) -> Option<crate::resolver::Setting> {
    config
        .group(&candidate.gid)
        .and_then(|group| {
            group
                .channels
                .iter()
                .find(|channel| channel.id == candidate.cid)
        })
        .and_then(crate::resolver::Setting::from_channel)
}

/// 代理身份，与 `AppState::probe_client` 构造同源。无效代理按直连处理。
pub(crate) fn proxy_identity(proxy: Option<&ProxyCfg>) -> String {
    let Some(proxy) = proxy else {
        return "direct".to_string();
    };
    let Some(url) = proxy.url() else {
        return "direct".to_string();
    };
    if reqwest::Proxy::all(&url).is_err() {
        return "direct".to_string();
    }
    let user = proxy.username().unwrap_or("");
    let pass = proxy.pass.as_deref().unwrap_or("");
    let mut payload = b"quality-proxy-identity:v1".to_vec();
    payload.extend_from_slice(&encode_length_prefixed(&[
        url.as_bytes(),
        user.as_bytes(),
        pass.as_bytes(),
    ]));
    format!("proxy:{}", sha256_hex(&payload))
}

/// 同步构造候选的探测缓存 key。
///
/// 解析脚本需异步解析得到实际 URL 时返回 `None`；调用方按无法定位处理。
/// 其余输入与 [`prepare_probe`] 和 worker 侧 key 构造保持一致。
pub(crate) fn probe_cache_key_for_candidate(
    config: &Config,
    candidate: &Candidate,
    ffprobe_ready: bool,
    resolve_upstream: bool,
) -> Option<cache::ProbeCacheKey> {
    let setting = candidate_resolver_setting(config, candidate);
    if resolve_upstream && setting.is_some() {
        return None;
    }
    let resolver_fingerprint = resolver_fingerprint(setting.as_ref(), &candidate.url);
    let dash_fallback = dash_url_change(candidate, config);
    let mode = if dash_fallback {
        ProbeMode::Reachability
    } else {
        required_probe_mode(config, &candidate.rules)
    };
    let ffprobe_ready = if config.quality.ffprobe {
        ffprobe_ready
    } else {
        false
    };
    let limits = probe_limits(config, PathBuf::new(), ffprobe_ready);
    let ffprobe_executed = mode == ProbeMode::Full && limits.ffprobe && ffprobe_ready;
    let proxy_identity = proxy_identity(candidate.proxy.as_ref());
    Some(cache::probe_cache_key(&cache::ProbeKeyInputs {
        actual_url: clean_url(&candidate.url),
        resolver_fingerprint: &resolver_fingerprint,
        mode,
        ffprobe_executed,
        ffprobe_ready,
        max_resolution_px: candidate.rules.max_resolution_px,
        limits: &limits,
        headers: &candidate.headers,
        proxy_identity: &proxy_identity,
    }))
}

/// 准备探测：解析脚本、实际 URL、档位、Host 键、请求头、代理与上限。
pub(crate) async fn prepare_probe(
    state: &Arc<AppState>,
    config: &Config,
    candidate: &Candidate,
    resolve: bool,
) -> PreparedProbe {
    let setting = candidate_resolver_setting(config, candidate);
    let resolver_fingerprint = resolver_fingerprint(setting.as_ref(), &candidate.url);
    let mut resolve_error = None;
    let probe_url = if resolve && setting.is_some() {
        match resolved_probe_url(state, config, candidate).await {
            Ok(Some(url)) => url,
            Ok(None) => candidate.url.clone(),
            Err(error) => {
                resolve_error = Some(format!("解析脚本失败: {error:#}"));
                candidate.url.clone()
            }
        }
    } else {
        candidate.url.clone()
    };
    let dash_fallback = dash_url_change(candidate, config);
    let mode = if dash_fallback {
        ProbeMode::Reachability
    } else {
        required_probe_mode(config, &candidate.rules)
    };
    let ffprobe_ready = if config.quality.ffprobe {
        state.ffprobe_ready().await
    } else {
        false
    };
    let limits = probe_limits(config, state.ffprobe(), ffprobe_ready);
    let ffprobe_executed = mode == ProbeMode::Full && limits.ffprobe && ffprobe_ready;
    let ffprobe_skipped = mode == ProbeMode::Full && limits.ffprobe && !ffprobe_ready;
    let mut prepared = PreparedProbe {
        probe_url,
        resolver_fingerprint,
        mode,
        ffprobe_executed,
        ffprobe_skipped,
        host_key: None,
        headers: candidate.headers.clone(),
        proxy: candidate.proxy.clone(),
        limits,
        resolve_error,
    };
    prepared.host_key = host_cache_key(candidate, &prepared);
    prepared
}

/// 旧引擎入口：运行内 URL 缓存命中后，再按调用方规则应用 Host 合并。
/// Host 合并通过时不再探测；合并判定失败时丢弃合并值并做真实探测。
pub(crate) async fn execute_prepared_probe(
    state: &Arc<AppState>,
    config: &Config,
    candidate: &Candidate,
    prepared: &PreparedProbe,
    memo: &std::sync::Mutex<RunMemo>,
    gates: &ProbeGates,
) -> CandidateOutcome {
    if let Some(error) = &prepared.resolve_error {
        let measurement = Measurement {
            reachable: true,
            probe_error: true,
            error: Some(error.clone()),
            ..Measurement::default()
        };
        let verdict = evaluate(&candidate.rules, &measurement);
        return CandidateOutcome {
            candidate: candidate.clone(),
            measurement,
            verdict,
            bytes: 0,
            duration_ms: 0,
            ffprobe_skipped: false,
        };
    }
    let dash_fallback = dash_url_change(candidate, config);
    let probe_mode = prepared.mode;
    let key = memo_fingerprint(&prepared.probe_url, candidate, probe_mode);
    let (url_cached, url_ffprobe_skipped, host_cached) = {
        let memo = memo.lock().unwrap_or_else(|error| error.into_inner());
        let url_cached = memo.get(key).cloned();
        let url_ffprobe_skipped = memo.ffprobe_skipped(key);
        let host_cached = host_reuse_entry(
            &memo,
            candidate,
            prepared,
            config.quality.ffprobe,
            dash_fallback,
        );
        (url_cached, url_ffprobe_skipped, host_cached)
    };
    if let Some(measurement) = url_cached {
        let verdict = if dash_fallback {
            reachability_only_verdict(&measurement)
        } else {
            evaluate(&candidate.rules, &measurement)
        };
        return CandidateOutcome {
            candidate: candidate.clone(),
            measurement,
            verdict,
            bytes: 0,
            duration_ms: 0,
            ffprobe_skipped: url_ffprobe_skipped,
        };
    }
    if let Some((_host_key, cached, _host_at)) = host_cached {
        let light = probe_with_tls_fallback(
            state,
            prepared,
            candidate,
            host_cache_probe_mode(&candidate.rules),
            gates,
        )
        .await;
        let bytes = light.bytes;
        let duration_ms = light.duration_ms;
        let ffprobe_skipped = light.ffprobe_skipped;
        let merged = reuse_host_measurement(light.measurement, &cached);
        let verdict = if dash_fallback {
            reachability_only_verdict(&merged)
        } else {
            evaluate(&candidate.rules, &merged)
        };
        if verdict.ok {
            // Host 合并结果不进入 URL 运行内缓存。
            return CandidateOutcome {
                candidate: candidate.clone(),
                measurement: merged,
                verdict,
                bytes,
                duration_ms,
                ffprobe_skipped,
            };
        }
        // 合并判定失败：丢弃合并值，继续执行不带 Host 合并的真实探测。
    }
    let outcome = execute_direct_prepared_probe(state, config, candidate, prepared, gates).await;
    let host_for_cache =
        should_use_host_cache(candidate, probe_mode, config.quality.ffprobe, dash_fallback)
            .then_some(prepared.host_key.as_deref())
            .flatten();
    memo.lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert_with_skip(
            key,
            host_for_cache,
            outcome.measurement.clone(),
            crate::schedule::now_epoch(),
            host_for_cache.is_some(),
            outcome.ffprobe_skipped,
        );
    outcome
}

/// 探测并在 TLS 证书校验失败时放宽证书校验重试一次。
///
/// 部分源站的切片域名证书与域名不匹配，但播放器通常忽略该问题并可正常播放。
/// 只在严格探测遇到证书错误时重试，避免放宽其他网络错误。
async fn probe_with_tls_fallback(
    state: &Arc<AppState>,
    prepared: &PreparedProbe,
    candidate: &Candidate,
    mode: ProbeMode,
    gates: &ProbeGates,
) -> ProbeOutput {
    let started = Instant::now();
    let client = state.probe_client_for_candidate(prepared.proxy.as_ref());
    let output = probe(
        &client,
        &prepared.probe_url,
        &prepared.headers,
        mode,
        candidate.rules.max_resolution_px,
        &prepared.limits,
        gates,
    )
    .await;
    if !output.tls_error {
        return output;
    }
    let remaining = prepared.limits.timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return output;
    }
    let relaxed = state.probe_client_relaxed_for_candidate(prepared.proxy.as_ref());
    tracing::debug!(
        source = "quality",
        url = %prepared.probe_url,
        "探测遇到 TLS 证书错误，放宽证书校验重试"
    );
    let mut retry_limits = prepared.limits.clone();
    retry_limits.timeout = remaining;
    probe(
        &relaxed,
        &prepared.probe_url,
        &prepared.headers,
        mode,
        candidate.rules.max_resolution_px,
        &retry_limits,
        gates,
    )
    .await
}

/// 按已准备参数执行真实直接探测。不读写 RunMemo，也不应用 Host 合并。
pub(crate) async fn execute_direct_prepared_probe(
    state: &Arc<AppState>,
    config: &Config,
    candidate: &Candidate,
    prepared: &PreparedProbe,
    gates: &ProbeGates,
) -> CandidateOutcome {
    if let Some(error) = &prepared.resolve_error {
        let measurement = Measurement {
            reachable: true,
            probe_error: true,
            error: Some(error.clone()),
            ..Measurement::default()
        };
        let verdict = evaluate(&candidate.rules, &measurement);
        return CandidateOutcome {
            candidate: candidate.clone(),
            measurement,
            verdict,
            bytes: 0,
            duration_ms: 0,
            ffprobe_skipped: false,
        };
    }
    let output = probe_with_tls_fallback(state, prepared, candidate, prepared.mode, gates).await;
    let verdict = if dash_url_change(candidate, config) {
        reachability_only_verdict(&output.measurement)
    } else {
        evaluate(&candidate.rules, &output.measurement)
    };
    CandidateOutcome {
        candidate: candidate.clone(),
        measurement: output.measurement,
        verdict,
        bytes: output.bytes,
        duration_ms: output.duration_ms,
        ffprobe_skipped: output.ffprobe_skipped,
    }
}

/// 探测一个候选。`resolve` 时先执行频道的解析脚本。
pub(crate) async fn probe_candidate(
    state: &Arc<AppState>,
    config: &Config,
    candidate: &Candidate,
    memo: &std::sync::Mutex<RunMemo>,
    resolve: bool,
    gates: &ProbeGates,
) -> CandidateOutcome {
    let prepared = prepare_probe(state, config, candidate, resolve).await;
    execute_prepared_probe(state, config, candidate, &prepared, memo, gates).await
}

fn paused_outcome(
    reason: &str,
    outcomes: &[CandidateOutcome],
    targets: &GateTargets,
    probe: &ProbeSignature,
) -> GateOutcome {
    let now = crate::schedule::now_epoch();
    let results = outcomes
        .iter()
        .map(|outcome| {
            let action = if outcome.verdict.ok {
                "held"
            } else {
                "removal_paused"
            };
            result_for(&outcome.candidate, outcome, action, now, probe)
        })
        .collect();
    GateOutcome::Paused {
        reason: reason.into(),
        results,
        stats: stats_for(outcomes, targets),
    }
}

fn sync_key(candidate: &Candidate) -> String {
    format!("sync:{}:{}", candidate.source_id, candidate.source_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{Group, QualityOverride};
    use crate::quality::rules::EffectiveRules;
    use crate::subs::Trace;
    use crate::subscription::{PlannedChannel, PlannedGroup};

    fn source() -> PlaylistSource {
        PlaylistSource {
            id: "s1".into(),
            mode: "sync".into(),
            ..PlaylistSource::default()
        }
    }

    fn probe() -> ProbeSignature {
        ProbeSignature::from_config(&Config::default(), false)
    }

    fn plan_with(keys: &[&str]) -> Plan {
        let mut groups = Vec::new();
        let mut channels = Vec::new();
        for key in keys {
            if groups.is_empty() {
                groups.push(PlannedGroup {
                    original: "体育".into(),
                    target: "group:体育".into(),
                    name: "体育".into(),
                    merge_id: String::new(),
                    count: keys.len(),
                    quality: None,
                });
            }
            channels.push(PlannedChannel {
                key: (*key).into(),
                id_base: (*key).into(),
                name: (*key).into(),
                source_name: (*key).into(),
                rule_key: (*key).into(),
                output_hidden: false,
                match_rule: String::new(),
                url: "http://up/live.m3u8".into(),
                source_group: "体育".into(),
                target: "group:体育".into(),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            });
        }
        Plan {
            channels,
            groups,
            duplicates: 0,
            trace: Trace {
                total: keys.len(),
                after_group: keys.len(),
                after_global_exclude: keys.len(),
                after_include: keys.len(),
                after_exclude: keys.len(),
                after_group_include: keys.len(),
            },
        }
    }

    fn config_with_existing(keys: &[&str]) -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.playlist.sources.push(source());
        config.groups.push(Group {
            id: "g".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "体育".into(),
            channels: keys
                .iter()
                .map(|key| crate::config::model::Channel {
                    id: (*key).into(),
                    name: (*key).into(),
                    url: "http://up/live.m3u8".into(),
                    source_id: "s1".into(),
                    source_key: (*key).into(),
                    ..Default::default()
                })
                .collect(),
            ..Group::default()
        });
        config
    }

    fn candidate(key: &str, url_change: bool) -> Candidate {
        Candidate {
            key: key.into(),
            scope: CandidateScope::Sync,
            source_id: "s1".into(),
            source_key: key.into(),
            gid: if url_change {
                "g".into()
            } else {
                String::new()
            },
            cid: if url_change {
                key.into()
            } else {
                String::new()
            },
            name: key.into(),
            target_group: "体育".into(),
            source_name: String::new(),
            source_group: String::new(),
            tvg_id: String::new(),
            url: "http://up/new.m3u8".into(),
            existing_url: url_change.then(|| "http://up/old.m3u8".into()),
            headers: Vec::new(),
            proxy: None,
            rules: EffectiveRules::default(),
            url_hash: url_hash_hex("http://up/new.m3u8"),
            is_url_change: url_change,
            sync_follow: true,
            offline_on_fail: false,
            interval_secs: 6 * 3600,
            previous_first_fail_at: None,
        }
    }

    fn outcome(key: &str, ok: bool, reason: Reason, url_change: bool) -> CandidateOutcome {
        CandidateOutcome {
            candidate: candidate(key, url_change),
            measurement: Measurement {
                reachable: !matches!(reason, Reason::Unreachable | Reason::ProbeError),
                probe_error: reason == Reason::ProbeError,
                http_status: None,
                delay_ms: None,
                speed_mib: None,
                width: None,
                height: None,
                error: None,
            },
            verdict: Verdict {
                ok,
                reachable: true,
                reason,
            },
            bytes: 0,
            duration_ms: 0,
            ffprobe_skipped: false,
        }
    }

    #[test]
    fn memo_fingerprint_separates_probe_settings() {
        let base = candidate("c1", true);
        let mut changed = base.clone();
        changed.headers = vec![("X-Test".into(), "a".into())];
        assert_ne!(
            memo_fingerprint(&base.url, &base, ProbeMode::Speed),
            memo_fingerprint(&base.url, &changed, ProbeMode::Speed),
            "请求头不同不得共享测量"
        );
        changed.headers.clear();
        changed.proxy = Some(crate::config::model::ProxyCfg {
            addr: "127.0.0.1:9".into(),
            ..Default::default()
        });
        assert_ne!(
            memo_fingerprint(&base.url, &base, ProbeMode::Speed),
            memo_fingerprint(&base.url, &changed, ProbeMode::Speed),
            "代理不同不得共享测量"
        );
        changed.proxy = None;
        changed.rules.max_resolution_px = Some(1280);
        assert_ne!(
            memo_fingerprint(&base.url, &base, ProbeMode::Speed),
            memo_fingerprint(&base.url, &changed, ProbeMode::Speed),
            "分辨率上限不同不得共享测量"
        );
        assert_ne!(
            memo_fingerprint(&base.url, &base, ProbeMode::Reachability),
            memo_fingerprint(&base.url, &base, ProbeMode::Speed),
            "探测档位不同不得共享测量"
        );
    }

    fn prepared_for(candidate: &Candidate) -> PreparedProbe {
        let limits = probe_limits(&Config::default(), "ffprobe".into(), false);
        let mut prepared = PreparedProbe {
            probe_url: candidate.url.clone(),
            resolver_fingerprint: "resolver".into(),
            mode: ProbeMode::Speed,
            ffprobe_executed: false,
            ffprobe_skipped: false,
            host_key: None,
            headers: candidate.headers.clone(),
            proxy: candidate.proxy.clone(),
            limits,
            resolve_error: None,
        };
        prepared.host_key = host_cache_key(candidate, &prepared);
        prepared
    }

    fn prepared_for_url(url: &str) -> PreparedProbe {
        let mut base = candidate("c1", false);
        base.url = url.into();
        prepared_for(&base)
    }

    #[test]
    fn host_cache_key_preserves_canonical_bytes() {
        let base = candidate("c1", true);
        let prepared = prepared_for(&base);
        assert_eq!(
            host_cache_key(&base, &prepared).expect("Host key").as_str(),
            concat!(
                "b76b41ea", "0e28a129", "eeda67ca", "6edbdc56", "1ec99535", "b4e6f7a2", "7f2b93b9",
                "db41fb5a"
            )
        );
    }

    #[test]
    fn host_cache_key_distinguishes_url_credentials() {
        let key = |url: &str| prepared_for_url(url).host_key.expect("Host key 应存在");
        let plain = key("http://up/live.m3u8");
        let left = key("http://alice:pw-a@up/live.m3u8");
        let other_pass = key("http://alice:pw-b@up/live.m3u8");
        let other_user = key("http://bob:pw-a@up/live.m3u8");
        assert_eq!(
            left,
            key("http://alice:pw-a@up/live.m3u8"),
            "相同 URL 鉴权身份稳定"
        );
        assert_ne!(plain, left, "URL 鉴权身份必须进入 Host key");
        assert_ne!(left, other_pass, "URL 密码不同不得共享 Host 测量");
        assert_ne!(left, other_user, "URL 用户名不同不得共享 Host 测量");
        assert_eq!(
            left,
            key("http://alice:pw-a@up/other.m3u8"),
            "同 host 同鉴权的路径不计"
        );
    }

    #[test]
    fn host_cache_key_changes_with_mode_resolution_and_limits() {
        let base = candidate("c1", true);
        let prepared = prepared_for(&base);
        let key = host_cache_key(&base, &prepared).expect("Host key");
        assert_eq!(key.len(), 64, "Host key 应为 SHA-256 十六进制");
        assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));

        for mode in [
            ProbeMode::Reachability,
            ProbeMode::Playlist,
            ProbeMode::Speed,
            ProbeMode::Full,
        ] {
            let mut changed = prepared.clone();
            changed.mode = mode;
            let changed_key = host_cache_key(&base, &changed).expect("Host key");
            if mode == ProbeMode::Speed {
                assert_eq!(changed_key, key, "相同档位 key 稳定");
            } else {
                assert_ne!(key, changed_key, "实际档位 {mode:?} 必须进入 Host key");
            }
        }

        let mut resolution = base.clone();
        resolution.rules.max_resolution_px = Some(1280 * 720);
        assert_ne!(
            key,
            host_cache_key(&resolution, &prepared).expect("Host key"),
            "max_resolution_px 必须进入 Host key"
        );

        type LimitMutation<'a> = (&'a str, Box<dyn Fn(&mut PreparedProbe)>);
        let limit_cases: Vec<LimitMutation<'_>> = vec![
            (
                "timeout_secs",
                Box::new(|item| item.limits.timeout += Duration::from_secs(1)),
            ),
            (
                "speed_timeout_secs",
                Box::new(|item| item.limits.speed_timeout += Duration::from_secs(1)),
            ),
            (
                "max_playlist_bytes",
                Box::new(|item| item.limits.max_playlist_bytes += 1),
            ),
            (
                "max_sample_bytes",
                Box::new(|item| item.limits.max_sample_bytes += 1),
            ),
            (
                "max_sample_secs",
                Box::new(|item| item.limits.max_sample_secs += 0.5),
            ),
            (
                "sample_segments",
                Box::new(|item| item.limits.sample_segments += 1),
            ),
            ("ffprobe", Box::new(|item| item.limits.ffprobe = true)),
            (
                "ffprobe_ready",
                Box::new(|item| item.limits.ffprobe_ready = true),
            ),
            (
                "ffprobe_timeout",
                Box::new(|item| item.limits.ffprobe_timeout += Duration::from_secs(1)),
            ),
            (
                "ffprobe_sample_bytes",
                Box::new(|item| item.limits.ffprobe_sample_bytes += 1),
            ),
            (
                "ffprobe_min_speed_mib",
                Box::new(|item| item.limits.ffprobe_min_speed_mib += 0.5),
            ),
        ];
        for (name, mutate) in limit_cases {
            let mut changed = prepared.clone();
            mutate(&mut changed);
            assert_ne!(
                key,
                host_cache_key(&base, &changed).expect("Host key"),
                "ProbeLimits.{name} 必须进入 Host key"
            );
        }
        let mut path_changed = prepared.clone();
        path_changed.limits.ffprobe_path = "other-ffprobe".into();
        assert_eq!(
            key,
            host_cache_key(&base, &path_changed).expect("Host key"),
            "ffprobe_path 不进入 Host key"
        );

        let mut with_header = prepared.clone();
        with_header.headers = vec![("X-Token".into(), "a".into())];
        let header_key = host_cache_key(&base, &with_header).expect("Host key");
        assert_ne!(key, header_key, "请求头值必须进入 Host key");
        let mut header_case = with_header.clone();
        header_case.headers = vec![("x-token".into(), "a".into())];
        assert_eq!(
            header_key,
            host_cache_key(&base, &header_case).expect("Host key"),
            "请求头名称大小写归一"
        );
        let mut ordered = prepared.clone();
        ordered.headers = vec![
            ("X-Token".into(), "a".into()),
            ("Referer".into(), "https://example.test/".into()),
        ];
        let mut reordered = prepared.clone();
        reordered.headers = ordered.headers.iter().rev().cloned().collect();
        assert_eq!(
            host_cache_key(&base, &ordered).expect("Host key"),
            host_cache_key(&base, &reordered).expect("Host key"),
            "请求头顺序归一"
        );
        let mut changed_value = ordered.clone();
        changed_value.headers[0].1 = "b".into();
        assert_ne!(
            host_cache_key(&base, &ordered).expect("Host key"),
            host_cache_key(&base, &changed_value).expect("Host key"),
            "请求头值变化必须改变 key"
        );

        let mut proxied = prepared.clone();
        proxied.proxy = Some(ProxyCfg {
            kind: "http".into(),
            addr: "http://proxy.example:8080".into(),
            user: Some("alice|p".into()),
            pass: Some("q".into()),
        });
        let proxy_key = host_cache_key(&base, &proxied).expect("Host key");
        assert_ne!(key, proxy_key, "代理身份必须进入 Host key");
        let mut other_credential = proxied.clone();
        other_credential.proxy = Some(ProxyCfg {
            kind: "http".into(),
            addr: "http://proxy.example:8080".into(),
            user: Some("alice".into()),
            pass: Some("p|q".into()),
        });
        assert_ne!(
            proxy_key,
            host_cache_key(&base, &other_credential).expect("Host key"),
            "代理凭据边界不得碰撞"
        );
    }

    #[test]
    fn host_cache_key_differs_for_different_hosts_and_schemes() {
        let base = candidate("c1", false);
        let http = prepared_for_url("http://up/live.m3u8");
        let https = prepared_for_url("https://up/live.m3u8");
        let other_port = prepared_for_url("http://up:8080/live.m3u8");
        let same_port = prepared_for_url("http://up:80/live.m3u8");
        let other_path = prepared_for_url("http://up/other.m3u8");
        let other_host = prepared_for_url("http://other/live.m3u8");

        let http_key = host_cache_key(&base, &http).expect("HTTP key");
        assert_ne!(http_key, host_cache_key(&base, &https).expect("HTTPS key"));
        assert_ne!(
            http_key,
            host_cache_key(&base, &other_port).expect("端口 key")
        );
        assert_ne!(
            http_key,
            host_cache_key(&base, &other_host).expect("Host key")
        );
        assert_eq!(
            http_key,
            host_cache_key(&base, &same_port).expect("默认端口等价"),
            "显式默认端口与隐式端口一致"
        );
        assert_eq!(
            http_key,
            host_cache_key(&base, &other_path).expect("同 Host 路径不计"),
            "Host key 不区分同一 origin 的路径"
        );
        let invalid = PreparedProbe {
            probe_url: "not a url".into(),
            ..http.clone()
        };
        assert!(host_cache_key(&base, &invalid).is_none(), "无效 URL 无 key");
    }

    #[test]
    fn host_merge_is_skipped_when_host_cache_disabled() {
        let mut candidate = candidate("c1", false);
        candidate.rules.host_cache = false;
        let prepared = prepared_for(&candidate);
        let host_key = prepared.host_key.clone().expect("Host key");
        let host_measurement = Measurement {
            reachable: true,
            speed_mib: Some(4.0),
            delay_ms: Some(20),
            ..Measurement::default()
        };
        let mut memo = RunMemo::default();
        memo.insert_host(host_key.clone(), host_measurement.clone(), 123);

        assert!(
            host_reuse_entry(&memo, &candidate, &prepared, false, false).is_none(),
            "host_cache=false 不得读取 Host 条目"
        );
        candidate.rules.host_cache = true;
        let (key, measurement, measured_at) =
            host_reuse_entry(&memo, &candidate, &prepared, false, false).expect("Host 条目");
        assert_eq!(key, host_key);
        assert_eq!(measurement.speed_mib, Some(4.0));
        assert_eq!(measured_at, 123);

        let mut full_prepared = prepared.clone();
        full_prepared.mode = ProbeMode::Full;
        assert!(
            host_reuse_entry(&memo, &candidate, &full_prepared, true, false).is_none(),
            "Full+ffprobe 必须停用 Host 合并"
        );
        assert!(
            host_reuse_entry(&memo, &candidate, &prepared, false, true).is_none(),
            "DASH 回退必须停用 Host 合并"
        );
    }

    fn cache_key_with_proxy_identity(proxy_identity: &str) -> String {
        let limits = probe_limits(&Config::default(), "ffprobe".into(), false);
        crate::quality::cache::probe_cache_key(&crate::quality::cache::ProbeKeyInputs {
            actual_url: "http://up/live.m3u8",
            resolver_fingerprint: "resolver",
            mode: ProbeMode::Reachability,
            ffprobe_executed: false,
            ffprobe_ready: false,
            max_resolution_px: None,
            limits: &limits,
            headers: &[],
            proxy_identity,
        })
        .as_hex()
        .to_string()
    }

    #[test]
    fn proxy_identity_length_prefixes_credentials_and_cache_key() {
        let proxy = |user: &str, pass: &str| ProxyCfg {
            kind: "http".into(),
            addr: "http://proxy.example:8080".into(),
            user: Some(user.into()),
            pass: Some(pass.into()),
        };
        let left = proxy("alice|p", "q");
        let right = proxy("alice", "p|q");
        let same = proxy("alice|p", "q");
        let left_identity = proxy_identity(Some(&left));
        let right_identity = proxy_identity(Some(&right));
        let same_identity = proxy_identity(Some(&same));
        assert_eq!(left_identity, same_identity, "相同代理凭据身份稳定");
        assert_ne!(left_identity, right_identity, "凭据边界不得因分隔符碰撞");
        let direct = proxy_identity(None);
        assert_eq!(direct, "direct");
        assert_eq!(
            proxy_identity(Some(&ProxyCfg::default())),
            direct,
            "无效代理按直连处理"
        );
        assert_ne!(left_identity, direct, "代理与直连身份必须不同");
        let left_key = cache_key_with_proxy_identity(&left_identity);
        assert_eq!(left_key, cache_key_with_proxy_identity(&same_identity));
        assert_ne!(
            left_key,
            cache_key_with_proxy_identity(&right_identity),
            "不同代理凭据不得共享缓存 key"
        );
        assert_ne!(
            left_key,
            cache_key_with_proxy_identity(&direct),
            "代理与直连不得共享缓存 key"
        );
    }

    #[test]
    fn host_cache_probes_reachability_and_merges_speed() {
        let cached = Measurement {
            reachable: true,
            speed_mib: Some(4.0),
            delay_ms: Some(20),
            ..Measurement::default()
        };
        let current = Measurement {
            reachable: true,
            delay_ms: Some(80),
            ..Measurement::default()
        };
        let merged = merge_host_measurement(current.clone(), &cached);
        assert_eq!(merged.speed_mib, Some(4.0), "速率可复用 Host 缓存");
        assert_eq!(merged.delay_ms, Some(80), "延迟用本频道实测值");
        let failed = Measurement {
            reachable: false,
            error: Some("404".into()),
            ..Measurement::default()
        };
        let merged = merge_host_measurement(failed.clone(), &cached);
        assert_eq!(merged, failed, "不可达时不得套用缓存成功值");
        assert_eq!(
            host_cache_probe_mode(&EffectiveRules::default()),
            ProbeMode::Reachability
        );
    }

    #[test]
    fn gate_new_candidate_exempt_by_source_channel_stays_kept() {
        let mut config = config_with_existing(&[]);
        config.playlist.sources[0]
            .quality_channels
            .insert("c1".into(), false);
        let plan = plan_with(&["c1"]);
        let targets = select_targets(&config, &config.playlist.sources[0], &plan, None, 10);
        assert_eq!(targets.new.len(), 0, "免检新候选不得探测");
        assert_eq!(targets.url_changed.len(), 0);
        assert_eq!(targets.kept.len(), 1);
        assert_eq!(targets.kept[0].key, "c1");
    }

    #[test]
    fn gate_new_candidate_exempt_by_url_key_stays_kept() {
        let mut config = config_with_existing(&[]);
        let url = "http://up/live.m3u8";
        config.playlist.sources[0]
            .quality_channels
            .insert(format!("url:{}", crate::naming::url_hash(url)), false);
        let plan = plan_with(&["c1"]);
        let targets = select_targets(&config, &config.playlist.sources[0], &plan, None, 10);
        assert_eq!(targets.new.len(), 0, "地址键免检的新候选不得探测");
        assert_eq!(targets.kept.len(), 1);
        assert_eq!(targets.kept[0].key, "c1");
    }

    #[test]
    fn gate_url_change_old_address_exempt_probes_new_address() {
        let mut config = config_with_existing(&["c1"]);
        let old_url = "http://up/live.m3u8";
        config.playlist.sources[0]
            .quality_channels
            .insert(format!("url:{}", crate::naming::url_hash(old_url)), false);
        let mut plan = plan_with(&["c1"]);
        plan.channels[0].url = "http://up/new.m3u8".into();
        let targets = select_targets(&config, &config.playlist.sources[0], &plan, None, 10);
        assert_eq!(targets.kept.len(), 0, "旧地址免检不得压掉新地址");
        assert_eq!(targets.url_changed.len(), 1);
        assert_eq!(targets.url_changed[0].key, "c1");
    }

    #[test]
    fn gate_source_channel_participate_overrides_source_exempt() {
        let mut config = config_with_existing(&[]);
        config.playlist.sources[0].quality = Some(QualityOverride {
            enabled: Some(false),
            ..Default::default()
        });
        config.playlist.sources[0]
            .quality_channels
            .insert("c1".into(), true);
        let plan = plan_with(&["c1"]);
        let targets = select_targets(&config, &config.playlist.sources[0], &plan, None, 10);
        assert_eq!(targets.new.len(), 1, "源频道显式参与应探测");
        assert!(targets.kept.is_empty());
    }

    #[test]
    fn gate_source_group_participate_overrides_source_exempt() {
        let mut config = config_with_existing(&[]);
        config.playlist.sources[0].quality = Some(QualityOverride {
            enabled: Some(false),
            ..Default::default()
        });
        config.playlist.sources[0]
            .quality_groups
            .insert("体育".into(), true);
        let plan = plan_with(&["c1"]);
        let targets = select_targets(&config, &config.playlist.sources[0], &plan, None, 10);
        assert_eq!(targets.new.len(), 1, "源分组显式参与应探测");
        assert!(targets.kept.is_empty());
    }

    #[test]
    fn gate_candidate_merges_group_headers() {
        let mut config = config_with_existing(&["c1"]);
        config.groups[0].headers =
            vec![serde_json::json!({ "name": "Referer", "value": "https://example.test/" })];
        config.groups[0]
            .extra
            .insert("user_agent".into(), serde_json::json!("GateUA/1.0"));
        let mut plan = plan_with(&["c1"]);
        plan.channels[0].url = "http://up/new.m3u8".into();
        let targets = select_targets(&config, &source(), &plan, None, 10);
        let headers = &targets.url_changed[0].headers;
        assert!(headers
            .iter()
            .any(|(name, value)| name == "Referer" && value == "https://example.test/"));
        assert!(headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("user-agent") && value == "GateUA/1.0"));
    }

    #[test]
    fn pinned_channel_url_change_is_not_targeted() {
        let mut config = config_with_existing(&["c1"]);
        config.groups[0].channels[0].sync_follow = false;
        let mut plan = plan_with(&["c1"]);
        plan.channels[0].url = "http://up/new.m3u8".into();
        let targets = select_targets(&config, &source(), &plan, None, 10);
        assert!(targets.url_changed.is_empty(), "固定频道不探测 URL 变化");
        assert!(targets.new.is_empty());
        assert_eq!(targets.kept.len(), 1, "固定频道原样保留");
    }

    #[test]
    fn guard_excludes_probe_errors_from_denominator() {
        let mut targets = GateTargets {
            url_changed: (0..10)
                .map(|index| candidate(&format!("c{index}"), true))
                .collect(),
            ..Default::default()
        };
        targets.new = (0..90)
            .map(|index| candidate(&format!("n{index}"), false))
            .collect();
        let mut outcomes: Vec<_> = (0..10)
            .map(|index| outcome(&format!("c{index}"), false, Reason::Unreachable, true))
            .collect();
        outcomes.extend(
            (0..90).map(|index| outcome(&format!("n{index}"), false, Reason::ProbeError, false)),
        );
        let guard = Guard {
            enabled: true,
            max_remove_ratio: 0.5,
            min_remove_count: 10,
            base_channels: 0,
        };
        assert!(
            matches!(
                decide(plan_with(&[]), &targets, &outcomes, &guard, &probe()),
                GateOutcome::Paused { .. }
            ),
            "探测错误不得稀释安全阀比例"
        );
    }

    #[test]
    fn guard_adaptive_min_protects_small_sources() {
        let guard = Guard {
            enabled: true,
            max_remove_ratio: 0.5,
            min_remove_count: 10,
            base_channels: 8,
        };
        assert!(guard_trips(&guard, 8, 8), "8 个频道全挂应触发安全阀");
        assert!(!guard_trips(&guard, 8, 4), "部分失败仍按原数量阈值");
        let tiny = Guard {
            base_channels: 2,
            ..guard
        };
        assert!(!guard_trips(&tiny, 2, 2), "不足 3 个频道不启用自适应");
    }

    #[test]
    fn dash_url_change_uses_reachability() {
        let mut config = Config::default();
        config.quality.probe_mode = "speed".into();
        let mut candidate = candidate("c1", true);
        candidate.url = "http://up/live.mpd".into();
        assert!(dash_url_change(&candidate, &config));
        candidate.is_url_change = false;
        assert!(!dash_url_change(&candidate, &config), "新候选仍按原档位");
        let reachable = Measurement {
            reachable: true,
            ..Measurement::default()
        };
        assert_eq!(reachability_only_verdict(&reachable).reason, Reason::Pass);
        let down = Measurement {
            reachable: false,
            ..Measurement::default()
        };
        assert_eq!(reachability_only_verdict(&down).reason, Reason::Unreachable);
        let error = Measurement {
            reachable: true,
            probe_error: true,
            ..Measurement::default()
        };
        assert_eq!(reachability_only_verdict(&error).reason, Reason::ProbeError);
    }

    #[test]
    fn gate_budget_zero_never_expires() {
        assert!(!gate_expired(Instant::now(), 0));
    }

    #[test]
    fn run_memo_dedupes_url_and_host() {
        let mut memo = RunMemo::default();
        let measurement = Measurement {
            reachable: true,
            speed_mib: Some(4.0),
            ..Measurement::default()
        };
        assert!(memo.get(1).is_none());
        memo.insert(1, None, measurement.clone(), false);
        assert_eq!(memo.get(1), Some(&measurement));
        memo.insert(2, Some("host-key"), measurement.clone(), true);
        assert_eq!(memo.get(2), Some(&measurement));
        assert_eq!(memo.get_host("host-key"), Some(&measurement));
        let (entry, measured_at) = memo.host_entry("host-key").expect("Host 条目");
        assert_eq!(entry, &measurement);
        assert_eq!(measured_at, 0);
        let failed = Measurement {
            reachable: false,
            ..Measurement::default()
        };
        memo.insert_host("bad-host".into(), failed, 10);
        assert!(
            memo.host_entry("bad-host").is_none(),
            "失败测量不进入 Host 表"
        );
    }

    #[test]
    fn new_failed_candidate_is_rejected_and_plan_keeps_passing() {
        let targets = GateTargets {
            new: vec![candidate("new1", false), candidate("new2", false)],
            ..Default::default()
        };
        let plan = plan_with(&["new1", "new2"]);
        let out = decide(
            plan,
            &targets,
            &[
                outcome("new1", true, Reason::Pass, false),
                outcome("new2", false, Reason::SpeedLow, false),
            ],
            &Guard {
                enabled: true,
                max_remove_ratio: 0.5,
                min_remove_count: 10,
                base_channels: 0,
            },
            &probe(),
        );
        match out {
            GateOutcome::Apply { plan, stats, .. } => {
                assert_eq!(plan.channels.len(), 1);
                assert_eq!(plan.channels[0].key, "new1");
                assert_eq!(stats.rejected, 1);
            }
            _ => panic!("应应用"),
        }
    }

    #[test]
    fn url_changed_probe_error_pauses_sync() {
        let targets = GateTargets {
            url_changed: vec![candidate("c1", true)],
            ..Default::default()
        };
        let out = decide(
            plan_with(&["c1"]),
            &targets,
            &[outcome("c1", false, Reason::ProbeError, true)],
            &Guard::default(),
            &probe(),
        );
        assert!(matches!(out, GateOutcome::Paused { .. }));
    }

    #[test]
    fn duplicate_count_change_pairs_existing_channel() {
        let config = config_with_existing(&["id:same#abcd1234"]);
        let mut plan = plan_with(&["id:same"]);
        plan.channels[0].url = "http://up/new.m3u8".into();
        let targets = select_targets(&config, &source(), &plan, None, 10);
        assert!(targets.new.is_empty(), "重复数变化不得当成新候选");
        assert_eq!(targets.url_changed.len(), 1, "应识别为 URL 变化");
        assert_eq!(targets.url_changed[0].gid, "g");
        assert_eq!(targets.url_changed[0].cid, "id:same#abcd1234");
        assert!(targets.url_changed[0].is_url_change);
    }

    #[test]
    fn truncation_keeps_admitted_and_advances_cursor() {
        let config = config_with_existing(&["new:1"]);
        let plan = plan_with(&["new:1", "new:2", "new:3", "new:4"]);
        let targets = select_targets(&config, &source(), &plan, Some("new:1"), 2);
        assert_eq!(
            targets
                .new
                .iter()
                .map(|item| item.key.as_str())
                .collect::<Vec<_>>(),
            vec!["new:2", "new:3"]
        );
        assert!(targets.truncated);
        assert_eq!(targets.cursor_after.as_deref(), Some("new:3"));
        assert_eq!(targets.remaining, 1);
        assert!(
            !targets.new.iter().any(|item| item.key == "new:1"),
            "已准入且未变化的频道不参与门控"
        );
    }

    #[test]
    fn unprocessed_new_candidates_are_not_admitted() {
        let targets = GateTargets {
            new: vec![candidate("new1", false)],
            new_all: vec!["new1".into(), "new2".into()],
            truncated: true,
            ..Default::default()
        };
        let plan = plan_with(&["new1", "new2"]);
        let out = decide(
            plan,
            &targets,
            &[outcome("new1", true, Reason::Pass, false)],
            &Guard::default(),
            &probe(),
        );
        match out {
            GateOutcome::Apply { plan, .. } => {
                assert_eq!(plan.channels.len(), 1);
                assert_eq!(plan.channels[0].key, "new1", "未处理的新候选不得准入");
            }
            _ => panic!("应应用"),
        }
    }

    #[test]
    fn guard_disabled_removes_failed_url_change() {
        let targets = GateTargets {
            url_changed: vec![candidate("c1", true)],
            ..Default::default()
        };
        let out = decide(
            plan_with(&["c1"]),
            &targets,
            &[outcome("c1", false, Reason::Unreachable, true)],
            &Guard::default(),
            &probe(),
        );
        match out {
            GateOutcome::Apply { plan, stats, .. } => {
                assert!(plan.channels.is_empty());
                assert_eq!(stats.removed, 1);
            }
            _ => panic!("应应用"),
        }
    }

    #[test]
    fn guard_trips_at_exact_threshold() {
        let targets = GateTargets {
            url_changed: (0..10).map(|i| candidate(&format!("c{i}"), true)).collect(),
            ..Default::default()
        };
        let outcomes: Vec<_> = (0..10)
            .map(|i| outcome(&format!("c{i}"), false, Reason::Unreachable, true))
            .collect();
        let guard = Guard {
            enabled: true,
            max_remove_ratio: 0.5,
            min_remove_count: 10,
            base_channels: 0,
        };
        assert!(matches!(
            decide(plan_with(&[]), &targets, &outcomes, &guard, &probe()),
            GateOutcome::Paused { .. }
        ));
    }

    #[test]
    fn guard_does_not_trip_below_min_count() {
        let targets = GateTargets {
            url_changed: (0..9).map(|i| candidate(&format!("c{i}"), true)).collect(),
            ..Default::default()
        };
        let outcomes: Vec<_> = (0..9)
            .map(|i| outcome(&format!("c{i}"), false, Reason::Unreachable, true))
            .collect();
        let guard = Guard {
            enabled: true,
            max_remove_ratio: 0.5,
            min_remove_count: 10,
            base_channels: 0,
        };
        assert!(matches!(
            decide(plan_with(&[]), &targets, &outcomes, &guard, &probe()),
            GateOutcome::Apply { .. }
        ));
    }

    #[test]
    fn full_ffprobe_skips_host_cache() {
        let mut candidate = candidate("sync:s1:c", false);
        candidate.rules.host_cache = true;
        assert!(!should_use_host_cache(
            &candidate,
            ProbeMode::Full,
            true,
            false
        ));
        assert!(should_use_host_cache(
            &candidate,
            ProbeMode::Full,
            false,
            false
        ));
        assert!(should_use_host_cache(
            &candidate,
            ProbeMode::Speed,
            true,
            false
        ));
        assert!(
            !should_use_host_cache(&candidate, ProbeMode::Full, true, true),
            "DASH 回退优先"
        );
        candidate.rules.host_cache = false;
        assert!(!should_use_host_cache(
            &candidate,
            ProbeMode::Speed,
            false,
            false
        ));
    }
}
