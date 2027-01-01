//! 周期与手动准入引擎：探测、判定、移出与结果提交。

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;

use crate::{
    config::model::{Channel, Config, Group},
    quality::{
        admission::{rule_hash, url_hash_hex, Candidate, CandidateScope, ProbeSignature},
        gate::{probe_candidate, CandidateOutcome, Guard, RunMemo},
        identity::PendingKind,
        probe::ProbeGates,
        rules::{effective_rules, Reason},
        state::{Entry, RunScope, FLAG_OK, FLAG_REACHABLE},
        store::{QualityResult, QualityStore},
        task_store::TaskStore,
    },
    state::AppState,
};

/// 任务触发方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunTrigger {
    Schedule,
    Manual,
}

impl RunTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Manual => "manual",
        }
    }
}

/// 一次任务参数。
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub run_id: String,
    pub trigger: RunTrigger,
    pub scope: RunScope,
    pub measure_only: bool,
}

/// 待移出频道。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub gid: String,
    pub cid: String,
    pub url_hash: String,
}

/// 任务汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSummary {
    pub run_id: String,
    pub tested: usize,
    pub admitted: usize,
    pub removed: usize,
    pub rejected: usize,
    pub skipped: usize,
    pub hidden: usize,
    pub paused_by_guard: bool,
    pub truncated: bool,
    pub remaining: usize,
    pub truncate_reason: String,
}

/// 判定结果。
#[derive(Debug, Clone, Default)]
pub struct EngineDecision {
    pub removals: Vec<Removal>,
    pub manual_entries: Vec<(String, String, Entry)>,
    pub results: Vec<QualityResult>,
    pub tested: usize,
    pub admitted: usize,
    pub removed: usize,
    pub rejected: usize,
    pub skipped: usize,
    pub hidden: usize,
    pub kept: usize,
    pub paused: bool,
}

/// 本轮选中的目标与截断前的到期总数。
#[derive(Debug, Clone)]
pub struct DueTargets {
    pub items: Vec<Candidate>,
    /// 通过全部过滤、尚未按单轮上限截断的目标数。
    pub total: usize,
}

/// 选出到期目标。
// 处理器签名由路由参数决定。
#[allow(clippy::too_many_arguments)]
pub fn due_targets(
    config: &Config,
    results: &QualityStore,
    pending: &TaskStore,
    scope: &RunScope,
    now: i64,
    limit: usize,
    measure_only: bool,
    include_not_due: bool,
    probe: &ProbeSignature,
) -> Result<DueTargets> {
    let pending_rows = pending.all_pending()?;
    let url_changes: HashSet<(&str, &str, &str)> = pending_rows
        .iter()
        .filter(|row| row.kind == PendingKind::UrlChange)
        .map(|row| {
            (
                row.source_id.as_str(),
                row.existing_gid.as_str(),
                row.existing_cid.as_str(),
            )
        })
        .collect();
    let mut items = Vec::new();
    let mut order = 0usize;
    for group in &config.groups {
        if group.access == "archived" {
            continue;
        }
        for channel in &group.channels {
            if channel.url.trim().is_empty()
                || !crate::quality::schedule::scope_matches_channel(scope, group, channel)
            {
                continue;
            }
            // 同源地址变更尚未落地时，旧频道不得被周期校验重新判定。
            if url_changes.contains(&(
                channel.source_id.as_str(),
                group.id.as_str(),
                channel.id.as_str(),
            )) {
                continue;
            }
            let source = source_of(config, channel);
            if let Some(source) = source {
                if !source.enabled {
                    continue;
                }
            }
            if crate::quality::exempt::channel_with_source(source, group, channel).is_some() {
                continue;
            }
            let rules = effective_rules(config, group, channel);
            if !measure_only && !rules.enabled {
                continue;
            }
            let manual = channel.source_id.is_empty();
            let key = if manual {
                format!("channel:{}/{}", group.id, channel.id)
            } else {
                format!("sync:{}:{}", channel.source_id, channel.source_key)
            };
            let current_url_hash = url_hash_hex(&channel.url);
            let mut previous = results.get(&key)?;
            if let Some(prev) = previous.as_ref() {
                if prev.url_hash != current_url_hash {
                    // 地址变化被门控暂停时，新地址还没写入配置。
                    // 此时按旧地址重测会把刚通过的新地址判死，破坏暂停语义。
                    if matches!(prev.action.as_str(), "held" | "removal_paused") {
                        continue;
                    }
                    if manual {
                        previous = None;
                    }
                }
            }
            let next_check_at = previous.as_ref().map_or(0, |result| result.next_check_at);
            let current_hash = rule_hash(&rules, probe);
            let next_due = previous
                .as_ref()
                .is_none_or(|result| result.next_check_at <= now);
            let stale_hash = previous.as_ref().is_some_and(|result| {
                result.rule_hash.is_empty() || result.rule_hash != current_hash
            });
            if !include_not_due && !next_due && !stale_hash {
                continue;
            }
            let retry = !measure_only
                && previous.as_ref().is_some_and(|result| {
                    matches!(result.action.as_str(), "held" | "removal_paused")
                });
            items.push((
                next_check_at,
                order,
                retry,
                Candidate {
                    key,
                    scope: if manual {
                        CandidateScope::Manual
                    } else {
                        CandidateScope::Sync
                    },
                    source_id: channel.source_id.clone(),
                    source_key: channel.source_key.clone(),
                    gid: group.id.clone(),
                    cid: channel.id.clone(),
                    name: channel.name.clone(),
                    target_group: group.name.clone(),
                    source_name: channel.source_name.clone(),
                    source_group: channel
                        .extra
                        .get("group_title")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    tvg_id: channel
                        .extra
                        .get("tvg_id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    url: channel.url.clone(),
                    existing_url: None,
                    headers: candidate_headers(group, channel),
                    proxy: config
                        .proxy_for(&group.id, &channel.id)
                        .or_else(|| source.and_then(|source| source.proxy.as_ref()))
                        .cloned(),
                    rules,
                    url_hash: current_url_hash,
                    is_url_change: false,
                    sync_follow: channel.sync_follow,
                    offline_on_fail: config.offline_on_fail_for(&group.id, &channel.id),
                    interval_secs: config.quality.interval_hours.saturating_mul(3_600),
                    previous_first_fail_at: previous
                        .as_ref()
                        .and_then(|result| result.first_fail_at),
                },
            ));
            order += 1;
        }
    }
    // 手动全量校验先重测上次暂停的频道，避免它们再次被预算截断留在队尾。
    // 按 next_check_at 轮转：刚测过的暂停频道让位给更久未测的频道。
    items.sort_by_key(|(next, order, retry, _)| {
        if include_not_due && *retry {
            (0u8, *next, *order)
        } else {
            (1u8, *next, *order)
        }
    });
    let mut items: Vec<Candidate> = items
        .into_iter()
        .map(|(_, _, _, candidate)| candidate)
        .collect();
    let total = items.len();
    if limit > 0 {
        items.truncate(limit);
    }
    Ok(DueTargets { items, total })
}

/// 移出提交前复核。
pub fn removal_allowed(config: &Config, removal: &Removal) -> bool {
    let Some(group) = config.group(&removal.gid) else {
        return false;
    };
    let Some(channel) = group
        .channels
        .iter()
        .find(|channel| channel.id == removal.cid)
    else {
        return false;
    };
    if channel.source_id.is_empty()
        || !channel.sync_follow
        || url_hash_hex(&channel.url) != removal.url_hash
    {
        return false;
    }
    let Some(source) = source_of(config, channel) else {
        return false;
    };
    source.enabled && effective_rules(config, group, channel).enabled
}

/// 判定一组探测结果。
pub fn decide(
    outcomes: &[CandidateOutcome],
    measure_only: bool,
    guard: &Guard,
    probe: &ProbeSignature,
) -> EngineDecision {
    let now = crate::schedule::now_epoch();
    let mut decision = EngineDecision {
        tested: outcomes.len(),
        ..EngineDecision::default()
    };
    let sync_removals = outcomes
        .iter()
        .filter(|outcome| {
            outcome.candidate.scope == CandidateScope::Sync
                && outcome.candidate.sync_follow
                && !outcome.verdict.ok
                && outcome.verdict.reason != Reason::ProbeError
        })
        .count();
    let sync_tested = outcomes
        .iter()
        .filter(|outcome| {
            outcome.candidate.scope == CandidateScope::Sync
                && outcome.candidate.sync_follow
                && !matches!(outcome.verdict.reason, Reason::ProbeError | Reason::Unknown)
        })
        .count();
    let paused = !measure_only && guard_trip(guard, sync_tested, sync_removals);

    for outcome in outcomes {
        let candidate = &outcome.candidate;
        if measure_only {
            // 同步频道只测量，不写结果。写 kept 会覆盖 admitted 行并改写计数。
            if candidate.scope == CandidateScope::Manual {
                decision
                    .results
                    .push(result_for(candidate, outcome, "kept", now, probe));
            }
            decision.kept += 1;
            continue;
        }
        match candidate.scope {
            CandidateScope::Manual => {
                if outcome.verdict.reason == Reason::ProbeError {
                    decision
                        .results
                        .push(result_for(candidate, outcome, "kept", now, probe));
                    decision.kept += 1;
                    continue;
                }
                let action = if outcome.verdict.ok {
                    "kept"
                } else if manual_hide_due(candidate, now) {
                    "hidden"
                } else {
                    "kept"
                };
                if action == "hidden" {
                    decision.hidden += 1;
                } else {
                    decision.kept += 1;
                }
                // 宽限内失败不写 QualityState，否则订阅渲染会立即下线。
                if action == "hidden" || outcome.verdict.ok {
                    decision.manual_entries.push((
                        candidate.gid.clone(),
                        candidate.cid.clone(),
                        entry_for(candidate, outcome, now),
                    ));
                }
                decision
                    .results
                    .push(result_for(candidate, outcome, action, now, probe));
            }
            CandidateScope::Sync => {
                if outcome.verdict.ok {
                    let action = if paused { "held" } else { "admitted" };
                    decision.admitted += 1;
                    decision
                        .results
                        .push(result_for(candidate, outcome, action, now, probe));
                } else if !candidate.sync_follow {
                    // 固定频道保留管理员编辑的字段，不参与移出。
                    decision.kept += 1;
                    decision
                        .results
                        .push(result_for(candidate, outcome, "kept", now, probe));
                } else if outcome.verdict.reason == Reason::ProbeError {
                    decision.skipped += 1;
                    decision
                        .results
                        .push(result_for(candidate, outcome, "skipped", now, probe));
                } else if paused {
                    decision.results.push(result_for(
                        candidate,
                        outcome,
                        "removal_paused",
                        now,
                        probe,
                    ));
                } else {
                    decision.removed += 1;
                    decision.removals.push(Removal {
                        gid: candidate.gid.clone(),
                        cid: candidate.cid.clone(),
                        url_hash: candidate.url_hash.clone(),
                    });
                    decision
                        .results
                        .push(result_for(candidate, outcome, "removed", now, probe));
                }
            }
        }
    }
    decision.paused = paused;
    decision
}

/// 探测期间配置被并发修改时，按最新配置重排的最大尝试次数。
const MAX_CONFIG_ATTEMPTS: usize = 3;

pub async fn run(state: &Arc<AppState>, spec: RunSpec) -> Result<RunSummary> {
    // 探测阶段不持准入锁，配置可能在探测期间被并发修改。
    // 记录探测前的配置版本，持锁提交前复核；版本不一致则丢弃本轮判定并按最新配置重排。
    for attempt in 0..MAX_CONFIG_ATTEMPTS {
        let config = (*state.snapshot()).clone();
        let revision = config.revision;
        // 每次尝试从零累计本轮进度，避免上轮探测残留。
        state.quality.update_run(|run| {
            run.tested = 0;
            run.bytes = 0;
        });
        let measure_only = spec.measure_only || !config.quality.enabled;
        let now = crate::schedule::now_epoch();
        let limit = if config.quality.max_channels_per_run == 0 {
            usize::MAX
        } else {
            usize::try_from(config.quality.max_channels_per_run).unwrap_or(usize::MAX)
        };
        // 每次尝试只检测一次 ffprobe 可用性。
        let probe = ProbeSignature::from_config(&config, state.ffprobe_ready().await);
        let concurrency = usize::try_from(config.quality.concurrency.clamp(1, 32)).unwrap_or(1);
        let capture_permits = crate::quality::probe::capture_permits(
            concurrency,
            (config.quality.ffprobe_sample_kb as usize).saturating_mul(1024),
        );
        let gates = ProbeGates {
            capture_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(capture_permits)),
            ffprobe_semaphore: state.ffprobe_pool.load_full(),
            ffprobe_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            max_ffprobe_per_run: config.quality.max_ffprobe_per_run,
        };
        let due = due_targets(
            &config,
            &state.quality_store,
            &state.task_store,
            &spec.scope,
            now,
            limit,
            measure_only,
            spec.trigger == RunTrigger::Manual,
            &probe,
        )?;
        let due_total = due.total;
        let targets = due.items;
        // 每次尝试按最新配置刷新任务参数。
        state.quality.update_run(|run| {
            run.phase = "probing".into();
            run.total = due_total;
            run.measure_only = measure_only;
            run.trigger = spec.trigger.as_str().into();
        });

        let guard = Guard {
            enabled: config.quality.guard_enabled,
            max_remove_ratio: config.quality.max_remove_ratio,
            min_remove_count: usize::try_from(config.quality.min_remove_count)
                .unwrap_or(usize::MAX),
            base_channels: guard_base_channels(&config, &spec.scope),
        };
        let budget_bytes = config.quality.budget_mb_per_run.saturating_mul(1024 * 1024);
        let time_budget = config.quality.gate_time_budget_secs;
        let started = Instant::now();
        let memo = std::sync::Mutex::new(RunMemo::default());
        let mut outcomes = Vec::new();
        let mut bytes = 0u64;
        let mut stop_reason: Option<&'static str> = None;
        for chunk in targets.chunks(concurrency) {
            if state.quality.is_cancelled() {
                stop_reason = Some("cancelled");
                break;
            }
            if budget_reached(bytes, budget_bytes) {
                stop_reason = Some("budget");
                break;
            }
            if time_budget_reached(started, time_budget) {
                stop_reason = Some("time");
                break;
            }
            let memo_ref = &memo;
            let config_ref = &config;
            let state_ref = state;
            let gates_ref = &gates;
            let jobs = chunk.iter().cloned().map(|candidate| {
                let state = state_ref;
                let config = config_ref;
                let memo = memo_ref;
                let gates = gates_ref;
                async move { probe_candidate(state, config, &candidate, memo, true, gates).await }
            });
            for outcome in futures_util::future::join_all(jobs).await {
                bytes = bytes.saturating_add(outcome.bytes);
                outcomes.push(outcome);
            }
            state.quality.update_run(|run| {
                run.tested = outcomes.len();
                run.bytes = bytes;
            });
        }

        // 预算、时限、取消或单轮频道上限导致未测完时，未测频道保持原结果。
        let remaining = due_total.saturating_sub(outcomes.len());
        let truncated = remaining > 0;
        let truncate_reason = stop_reason.map(str::to_string).unwrap_or_else(|| {
            if due_total > targets.len() {
                "limit".into()
            } else {
                String::new()
            }
        });

        let mut decision = decide(&outcomes, measure_only, &guard, &probe);
        // 探测阶段不持准入锁。只在最终提交阶段持有，避免阻塞同步门控。
        let admission = state.admission_lock.lock().await;
        // 探测期间配置已变化：丢弃旧判定，不写结果、meta 或成员变更。
        if state.snapshot().revision != revision {
            drop(admission);
            if attempt + 1 >= MAX_CONFIG_ATTEMPTS {
                anyhow::bail!("配置在探测期间持续变化，已放弃本轮质量校验");
            }
            continue;
        }
        for result in &mut decision.results {
            if result.scope == "sync" {
                result.source_generation =
                    state.task_store.source_generation_for(&result.source_id);
            }
        }
        let EngineDecision {
            removals,
            manual_entries,
            mut results,
            tested,
            admitted,
            removed,
            rejected,
            skipped,
            hidden,
            paused,
            kept,
        } = decision;
        for result in &mut results {
            result.run_id = spec.run_id.clone();
        }
        let summary = RunSummary {
            run_id: spec.run_id.clone(),
            tested,
            admitted,
            removed,
            rejected,
            skipped,
            hidden,
            paused_by_guard: paused,
            truncated,
            remaining,
            truncate_reason: truncate_reason.clone(),
        };
        let mut meta = vec![
            ("last_run_at".to_string(), now.to_string()),
            ("last_run_id".to_string(), spec.run_id.clone()),
            (
                "last_run_summary".to_string(),
                serde_json::json!({
                    "tested": tested,
                    "admitted": admitted,
                    "removed": removed,
                    "rejected": rejected,
                    "skipped": skipped,
                    "hidden": hidden,
                    "kept": kept,
                    "paused": paused,
                    "truncated": truncated,
                    "remaining": remaining,
                    "truncate_reason": truncate_reason,
                })
                .to_string(),
            ),
        ];
        // 只有触发安全阀或全量校验才更新全局记录。
        // 小范围校验不触发安全阀时，不能清除其他范围留下的告警。
        if paused || matches!(spec.scope, RunScope::All) {
            meta.push((
                "guard_tripped_at".to_string(),
                if paused {
                    now.to_string()
                } else {
                    String::new()
                },
            ));
            meta.push((
                crate::quality::GUARD_TRIPPED_KIND.to_string(),
                if paused {
                    crate::quality::GUARD_TRIPPED_QUALITY.to_string()
                } else {
                    String::new()
                },
            ));
        }

        let manual_entries = if removals.is_empty() || measure_only {
            state.commit_quality_results(&meta, results, |config, results| {
                revalidate_results(config, results);
                keep_existing_manual(config, manual_entries.clone())
            })?
        } else {
            let mut accepted = Vec::new();
            state.mutate_admission_locked_without_hooks(&meta, |config| {
                for removal in &removals {
                    if removal_allowed(config, removal) {
                        if let Some(group) = config.group_mut(&removal.gid) {
                            group.channels.retain(|channel| channel.id != removal.cid);
                        }
                    } else if let Some(result) = results
                        .iter_mut()
                        .find(|result| result.gid == removal.gid && result.cid == removal.cid)
                    {
                        result.action = "skipped".into();
                        result.reason = "source_changed".into();
                    }
                }
                revalidate_results(config, &mut results);
                accepted = keep_existing_manual(config, manual_entries);
                Ok(results)
            })?;
            accepted
        };
        for (gid, cid, entry) in manual_entries {
            state.quality.put(&gid, &cid, entry);
        }
        state.quality.update_run(|run| {
            run.phase = if paused {
                "paused_by_guard".into()
            } else if stop_reason == Some("cancelled") || (run.cancelled && !truncated) {
                "cancelled".into()
            } else if truncated {
                "truncated".into()
            } else {
                "done".into()
            };
            run.admitted = admitted;
            run.removed = removed;
            run.rejected = rejected;
            run.skipped = skipped;
            run.hidden = hidden;
            run.paused_by_guard = paused;
            run.truncated = truncated;
            run.remaining = remaining;
            run.truncate_reason = truncate_reason;
            run.measure_only = measure_only;
            run.tested = tested;
            run.bytes = bytes;
        });
        state.quality.finish_run_id(&spec.run_id);
        return Ok(summary);
    }
    unreachable!("最后一次配置尝试必定返回或报错")
}

fn budget_reached(bytes: u64, budget_bytes: u64) -> bool {
    budget_bytes > 0 && bytes >= budget_bytes.saturating_mul(9) / 10
}

/// 单轮墙钟是否耗尽。0 表示不限制。
fn time_budget_reached(started: Instant, budget_secs: u64) -> bool {
    budget_secs > 0 && started.elapsed() >= Duration::from_secs(budget_secs)
}

/// 提交前按最新配置复核。频道已删除、源已停用或地址已变化时不改结果状态。
///
/// 移出结果本身会让频道不再存在，因此要保留。否则结果表仍显示旧的
/// `admitted`，与配置不一致。
fn revalidate_results(config: &Config, results: &mut Vec<QualityResult>) {
    results.retain_mut(|result| {
        let is_removal = matches!(result.action.as_str(), "removed" | "source_removed");
        let Some(group) = config.group(&result.gid) else {
            return is_removal;
        };
        let Some(channel) = group
            .channels
            .iter()
            .find(|channel| channel.id == result.cid)
        else {
            return is_removal;
        };
        if result.scope == "manual" {
            return channel.source_id.is_empty();
        }
        let source_ok = config
            .playlist
            .sources
            .iter()
            .any(|source| source.id == result.source_id && source.enabled);
        if !source_ok || url_hash_hex(&channel.url) != result.url_hash {
            result.action = "skipped".into();
            result.reason = "source_changed".into();
            result.ok = false;
        }
        true
    });
}

fn keep_existing_manual(
    config: &Config,
    entries: Vec<(String, String, Entry)>,
) -> Vec<(String, String, Entry)> {
    entries
        .into_iter()
        .filter(|(gid, cid, _)| {
            config
                .group(gid)
                .and_then(|group| group.channels.iter().find(|channel| &channel.id == cid))
                .is_some_and(|channel| channel.source_id.is_empty())
        })
        .collect()
}

pub(crate) fn manual_hide_due(candidate: &Candidate, now: i64) -> bool {
    if !candidate.offline_on_fail {
        return false;
    }
    if candidate.rules.stale_keep_secs == 0 {
        return true;
    }
    let Some(first_fail) = candidate.previous_first_fail_at else {
        return false;
    };
    let grace = i64::try_from(candidate.rules.stale_keep_secs).unwrap_or(i64::MAX);
    now.saturating_sub(first_fail) >= grace
}

fn guard_trip(guard: &Guard, tested: usize, removals: usize) -> bool {
    guard.enabled
        && tested > 0
        && removals >= guard.effective_min_remove_count(removals)
        && removals as f64 / tested as f64 >= guard.max_remove_ratio
}

fn source_of<'a>(
    config: &'a Config,
    channel: &Channel,
) -> Option<&'a crate::config::model::PlaylistSource> {
    config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == channel.source_id)
}

/// 本轮范围内可移出的同步频道总数，用于小源安全阀阈值。
pub(crate) fn guard_base_channels(config: &Config, scope: &RunScope) -> usize {
    config
        .groups
        .iter()
        .filter(|group| group.access != "archived")
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(move |channel| {
                    crate::quality::schedule::scope_matches_channel(scope, group, channel)
                })
                .filter(|channel| !channel.source_id.is_empty() && channel.sync_follow)
                .filter(|channel| {
                    source_of(config, channel).is_some_and(|source| source.enabled)
                        && effective_rules(config, group, channel).enabled
                })
        })
        .count()
}

pub(crate) fn candidate_headers(group: &Group, channel: &Channel) -> Vec<(String, String)> {
    use crate::http::routes::stream::{merge_upstream_headers, user_agent};
    merge_upstream_headers(
        &group.headers,
        user_agent(&group.extra),
        &channel.headers,
        user_agent(&channel.extra),
    )
}

pub(crate) fn entry_for(candidate: &Candidate, outcome: &CandidateOutcome, now: i64) -> Entry {
    let ok = outcome.verdict.ok;
    Entry {
        url_hash: crate::quality::state::url_hash(&candidate.url),
        checked_at: now,
        first_fail_at: if ok {
            None
        } else if outcome.verdict.reason == Reason::ProbeError {
            candidate.previous_first_fail_at
        } else {
            candidate.previous_first_fail_at.or(Some(now))
        },
        last_ok_at: ok.then_some(now),
        next_check_at: now.saturating_add(candidate.interval_secs as i64),
        delay_ms: outcome.measurement.delay_ms.unwrap_or(0),
        speed_kib: outcome
            .measurement
            .speed_mib
            .map(|speed| (speed * 1024.0).clamp(0.0, u32::MAX as f64) as u32)
            .unwrap_or(0),
        width: outcome.measurement.width.unwrap_or(0),
        height: outcome.measurement.height.unwrap_or(0),
        flags: (if ok { FLAG_OK } else { 0 })
            | (if outcome.measurement.reachable {
                FLAG_REACHABLE
            } else {
                0
            }),
        reason: outcome.verdict.reason,
        consecutive_fails: 0,
    }
}

fn result_for(
    candidate: &Candidate,
    outcome: &CandidateOutcome,
    action: &str,
    now: i64,
    probe: &ProbeSignature,
) -> QualityResult {
    QualityResult {
        key: candidate.key.clone(),
        scope: if candidate.scope == CandidateScope::Manual {
            "manual"
        } else {
            "sync"
        }
        .into(),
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
        delay_ms: outcome.measurement.delay_ms,
        speed_kib: outcome
            .measurement
            .speed_mib
            .map(|speed| (speed * 1024.0).clamp(0.0, u32::MAX as f64) as u32),
        width: outcome.measurement.width,
        height: outcome.measurement.height,
        http_status: outcome.measurement.http_status,
        checked_at: now,
        next_check_at: now.saturating_add(candidate.interval_secs as i64),
        first_fail_at: if outcome.verdict.ok {
            None
        } else if outcome.verdict.reason == Reason::ProbeError {
            candidate.previous_first_fail_at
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::model::{Channel, Group, PlaylistSource},
        quality::{
            admission::{rule_hash, Candidate, CandidateScope, ProbeSignature},
            gate::CandidateOutcome,
            identity::PENDING_PAYLOAD_VERSION,
            rules::{Measurement, Verdict},
            task_store::{GuardScope, NewPending, PendingState, TaskStore},
        },
    };
    use serde_json::json;

    fn candidate(key: &str, manual: bool, offline: bool) -> Candidate {
        Candidate {
            key: key.into(),
            scope: if manual {
                CandidateScope::Manual
            } else {
                CandidateScope::Sync
            },
            source_id: if manual { String::new() } else { "s1".into() },
            source_key: if manual { String::new() } else { key.into() },
            gid: "g".into(),
            cid: "c".into(),
            name: "c".into(),
            target_group: "组".into(),
            source_name: String::new(),
            source_group: String::new(),
            tvg_id: String::new(),
            url: "http://up/live.m3u8".into(),
            existing_url: None,
            headers: Vec::new(),
            proxy: None,
            rules: crate::quality::rules::EffectiveRules::default(),
            url_hash: url_hash_hex("http://up/live.m3u8"),
            is_url_change: false,
            sync_follow: true,
            offline_on_fail: offline,
            interval_secs: 6 * 3600,
            previous_first_fail_at: None,
        }
    }

    fn outcome(
        key: &str,
        manual: bool,
        offline: bool,
        ok: bool,
        reason: Reason,
    ) -> CandidateOutcome {
        CandidateOutcome {
            candidate: candidate(key, manual, offline),
            measurement: Measurement::default(),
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

    fn probe() -> ProbeSignature {
        ProbeSignature::from_config(&Config::default(), false)
    }

    fn test_stores(dir: &std::path::Path) -> (QualityStore, TaskStore) {
        let conn = crate::db::connect(&dir.join("tvb.db")).expect("db");
        (QualityStore::new(conn.clone()), TaskStore::new(conn))
    }

    fn config_with_sync_channel() -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "g".into(),
            origin: "sync".into(),
            channels: vec![Channel {
                id: "c".into(),
                url: "http://up/live.m3u8".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        config
    }

    /// 延迟指定毫秒才返回 200 的本地源。
    async fn delayed_source_ms(delay_ms: u64) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        });
        format!("http://{addr}/live.m3u8")
    }

    /// 延迟 200ms 才返回 200 的本地源。
    async fn delayed_source() -> String {
        delayed_source_ms(200).await
    }

    /// 立即返回 200 的本地源。
    async fn instant_source() -> String {
        delayed_source_ms(0).await
    }

    #[tokio::test]
    async fn engine_does_not_hold_admission_lock_while_probing() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let url = delayed_source().await;
        let mut config = Config::default();
        config.cache.disk_path = dir.join("cache").to_string_lossy().into_owned();
        config.quality.enabled = true;
        config.quality.probe_mode = "reachability".into();
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            origin: "sync".into(),
            channels: vec![Channel {
                id: "c".into(),
                name: "c".into(),
                url,
                source_id: "s1".into(),
                source_key: "c".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });
        let state = Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config,
                Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        *state.ffprobe_ready.write().await = Some(false);
        assert!(state.quality.try_start_run("q-test", "manual", 0, false));

        let admission = state.admission_lock.lock().await;
        let run_state = state.clone();
        let handle = tokio::spawn(async move {
            run(
                &run_state,
                RunSpec {
                    run_id: "q-test".into(),
                    trigger: RunTrigger::Manual,
                    scope: RunScope::All,
                    measure_only: false,
                },
            )
            .await
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_probing = false;
        while Instant::now() < deadline {
            if state
                .quality
                .run_status()
                .is_some_and(|run| run.phase == "probing")
            {
                saw_probing = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(admission);
        let result = handle.await.expect("任务结束");
        assert!(saw_probing, "探测期间不得持有 admission_lock");
        let summary = result.expect("运行");
        assert_eq!(summary.tested, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn engine_retries_when_config_revision_changes_during_probe() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let url_a = delayed_source_ms(300).await;
        let url_b = instant_source().await;
        let mut config = Config::default();
        config.cache.disk_path = dir.join("cache").to_string_lossy().into_owned();
        config.quality.enabled = true;
        config.quality.probe_mode = "reachability".into();
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            origin: "sync".into(),
            channels: vec![Channel {
                id: "c".into(),
                name: "c".into(),
                url: url_a,
                source_id: "s1".into(),
                source_key: "c".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });
        let state = Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config,
                Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        *state.ffprobe_ready.write().await = Some(false);
        assert!(state.quality.try_start_run("q-retry", "manual", 0, false));
        let revision_before = state.snapshot().revision;

        let run_state = state.clone();
        let handle = tokio::spawn(async move {
            run(
                &run_state,
                RunSpec {
                    run_id: "q-retry".into(),
                    trigger: RunTrigger::Manual,
                    scope: RunScope::All,
                    measure_only: false,
                },
            )
            .await
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_probing = false;
        while Instant::now() < deadline {
            if state
                .quality
                .run_status()
                .is_some_and(|run| run.phase == "probing")
            {
                saw_probing = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(saw_probing, "应进入探测阶段");

        let url_b_for_mutate = url_b.clone();
        state
            .mutate(move |config| {
                config.groups[0].channels[0].url = url_b_for_mutate;
                Ok(())
            })
            .await
            .expect("修改频道地址");
        assert!(
            state.snapshot().revision > revision_before,
            "配置修改应递增 revision"
        );

        let summary = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("run 应完成")
            .expect("任务结束")
            .expect("运行成功");
        assert_eq!(summary.tested, 1);
        assert_eq!(summary.admitted, 1);
        let result = state
            .quality_store
            .get("sync:s1:c")
            .expect("查询结果")
            .expect("应有质量结果");
        assert_eq!(result.action, "admitted");
        assert_eq!(result.url_hash, url_hash_hex(&url_b));
        assert_eq!(result.url, url_b);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn legacy_engine_removal_does_not_trigger_config_hooks() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        // 本地确定性失败端点：对任何请求立即返回 404。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let url = format!("http://{addr}/missing.m3u8");
        let mut config = Config::default();
        config.cache.disk_path = dir.join("cache").to_string_lossy().into_owned();
        config.quality.enabled = true;
        config.quality.queue_enabled = false;
        config.quality.probe_mode = "reachability".into();
        config.quality.guard_enabled = false;
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            channels: vec![Channel {
                id: "c".into(),
                name: "c".into(),
                url,
                source_id: "s1".into(),
                source_key: "c".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });
        let state = Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config,
                Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        *state.ffprobe_ready.write().await = Some(false);
        let now = crate::schedule::now_epoch();
        let plan_hash = {
            let config = state.snapshot();
            crate::quality::identity::plan_hash(&config, &config.playlist.sources[0])
        };
        {
            let mut conn = state.conn.lock().unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction().expect("事务");
            TaskStore::put_source_state_tx(
                &tx,
                &crate::quality::task_store::SourceState {
                    source_id: "s1".into(),
                    incarnation: "inc".into(),
                    generation: 1,
                    plan_hash: plan_hash.clone(),
                    resync_due: 0,
                    recovery_attempts: 0,
                    recovery_next_due: 0,
                    updated_at: now,
                },
            )
            .expect("写源状态");
            tx.commit().expect("提交");
        }
        assert!(state.quality.try_start_run("q-removal", "manual", 0, false));
        let summary = run(
            &state,
            RunSpec {
                run_id: "q-removal".into(),
                trigger: RunTrigger::Manual,
                scope: RunScope::All,
                measure_only: false,
            },
        )
        .await
        .expect("运行");
        assert_eq!(summary.removed, 1, "{summary:?}");
        assert!(state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.id != "c"));
        let result = state
            .quality_store
            .get("sync:s1:c")
            .expect("读取结果")
            .expect("移出结果必须写入");
        assert_eq!(result.action, "removed");
        let after = state
            .task_store
            .source_state("s1")
            .expect("查询源状态")
            .expect("s1 状态");
        assert_eq!(after.generation, 1, "内部移出不得触发钩子自增代次");
        assert_eq!(after.resync_due, 0, "内部移出不得触发钩子设置 resync_due");
        assert_eq!(
            after.plan_hash, plan_hash,
            "内部移出不得触发钩子改写 plan_hash"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn due_targets_skips_materialized_channel_with_pending_url_change() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let conn = crate::db::connect(&dir.join("tvb.db")).expect("db");
        let store = QualityStore::new(conn.clone());
        let tasks = TaskStore::new(conn.clone());
        let mut config = config_with_sync_channel();
        config.groups[0].channels[0].source_key = "k1".into();
        config.groups[0].channels.push(Channel {
            id: "c2".into(),
            url: "http://up/other.m3u8".into(),
            source_id: "s1".into(),
            source_key: "k2".into(),
            ..Channel::default()
        });
        {
            let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
            let tx = guard.transaction().expect("tx");
            TaskStore::replace_source_pending_tx(
                &tx,
                "s1",
                &[NewPending {
                    source_id: "s1".into(),
                    incarnation: "i1".into(),
                    generation: 1,
                    kind: crate::quality::identity::PendingKind::UrlChange,
                    existing_gid: "g".into(),
                    existing_cid: "c".into(),
                    existing_key: "k1".into(),
                    existing_url_hash: url_hash_hex("http://up/live.m3u8"),
                    planned_key: "sync:s1:k1-new".into(),
                    candidate_fingerprint: "fp".into(),
                    payload_version: PENDING_PAYLOAD_VERSION,
                    payload: "{}".into(),
                    plan_hash: "plan".into(),
                    state: PendingState::AwaitingProbe,
                    attempts: 0,
                    guard_scope: GuardScope::Source,
                    next_due: 100,
                }],
            )
            .expect("写 pending");
            tx.commit().expect("提交");
        }
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &ProbeSignature::from_config(&config, false),
        )
        .expect("到期目标")
        .items;
        assert_eq!(due.len(), 1, "只跳过有 pending 地址变更的频道");
        assert_eq!(due[0].cid, "c2");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guard_base_channels_uses_channel_effective_mode() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "mix".into(),
            mode: "passthrough".into(),
            channels: vec![
                Channel {
                    id: "inherit".into(),
                    url: "http://up/a.m3u8".into(),
                    source_id: "s1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
                Channel {
                    id: "proxied".into(),
                    url: "http://up/b.m3u8".into(),
                    mode: Some("proxy".into()),
                    source_id: "s1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
            ],
            ..Group::default()
        });
        config.quality.probe_passthrough = false;

        assert_eq!(guard_base_channels(&config, &RunScope::All), 2);
    }

    #[test]
    fn due_targets_includes_passthrough_and_respects_source_exemption() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let conn = crate::db::connect(&dir.join("tvb.db")).expect("db");
        let store = QualityStore::new(conn.clone());
        let tasks = TaskStore::new(conn);
        let mut config = config_with_sync_channel();
        config.quality.probe_passthrough = false;
        config.groups[0].mode = "passthrough".into();

        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &ProbeSignature::from_config(&config, false),
        )
        .expect("到期目标")
        .items;
        assert_eq!(due.len(), 1, "直通同步频道必须进入质量检测");
        assert_eq!(due[0].cid, "c");

        config.playlist.sources[0].quality = Some(crate::config::model::QualityOverride {
            enabled: Some(false),
            ..Default::default()
        });
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &ProbeSignature::from_config(&config, false),
        )
        .expect("到期目标")
        .items;
        assert!(due.is_empty(), "源级免检必须跳过直通频道");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guard_pauses_sync_removals() {
        let outcomes: Vec<_> = (0..10)
            .map(|i| {
                outcome(
                    &format!("sync:s1:c{i}"),
                    false,
                    false,
                    false,
                    Reason::Unreachable,
                )
            })
            .collect();
        let guard = Guard {
            enabled: true,
            max_remove_ratio: 0.5,
            min_remove_count: 10,
            base_channels: 0,
        };
        let decision = decide(&outcomes, false, &guard, &probe());
        assert!(decision.paused);
        assert!(decision.removals.is_empty());
        assert_eq!(
            decision
                .results
                .iter()
                .filter(|item| item.action == "removal_paused")
                .count(),
            10
        );
    }

    #[test]
    fn measure_only_never_removes_or_hides() {
        let outcomes = vec![outcome(
            "channel:g/c",
            true,
            true,
            false,
            Reason::Unreachable,
        )];
        let decision = decide(&outcomes, true, &Guard::default(), &probe());
        assert!(decision.removals.is_empty());
        assert!(decision.manual_entries.is_empty());
        assert_eq!(decision.results[0].action, "kept");
    }

    #[test]
    fn manual_hide_requires_offline_on_fail() {
        let decision = decide(
            &[outcome(
                "channel:g/c",
                true,
                true,
                false,
                Reason::Unreachable,
            )],
            false,
            &Guard::default(),
            &probe(),
        );
        assert_eq!(decision.results[0].action, "hidden");
        assert_eq!(decision.manual_entries.len(), 1);
    }

    #[test]
    fn removal_revalidation_skips_changed_source_or_url() {
        let mut config = config_with_sync_channel();
        let removal = Removal {
            gid: "g".into(),
            cid: "c".into(),
            url_hash: url_hash_hex("http://up/live.m3u8"),
        };
        assert!(removal_allowed(&config, &removal));
        config.groups[0].channels[0].url = "http://up/changed.m3u8".into();
        assert!(
            !removal_allowed(&config, &removal),
            "URL 变化时不得按旧结果移出"
        );
        config.groups[0].channels[0].url = "http://up/live.m3u8".into();
        config.playlist.sources[0].enabled = false;
        assert!(!removal_allowed(&config, &removal), "源停用后不得移出");
        config.playlist.sources[0].enabled = true;
        config.playlist.sources[0].quality = Some(crate::config::model::QualityOverride {
            enabled: Some(false),
            ..Default::default()
        });
        config.groups[0].quality = Some(crate::config::model::QualityOverride {
            enabled: Some(true),
            ..Default::default()
        });
        assert!(removal_allowed(&config, &removal), "分组强制参与时允许移出");
    }

    #[test]
    fn periodic_probe_uses_source_proxy() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let mut config = config_with_sync_channel();
        config.playlist.sources[0].proxy = Some(crate::config::model::ProxyCfg {
            addr: "127.0.0.1:9".into(),
            ..Default::default()
        });
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &ProbeSignature::from_config(&config, false),
        )
        .expect("到期目标")
        .items;
        assert_eq!(due.len(), 1);
        assert_eq!(
            due[0].proxy.as_ref().map(|proxy| proxy.addr.as_str()),
            Some("127.0.0.1:9"),
            "周期探测必须沿用源代理"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn group_participate_overrides_source_exempt() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let mut config = config_with_sync_channel();
        config.playlist.sources[0].quality = Some(crate::config::model::QualityOverride {
            enabled: Some(false),
            ..Default::default()
        });
        config.groups[0].quality = Some(crate::config::model::QualityOverride {
            enabled: Some(true),
            ..Default::default()
        });
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &ProbeSignature::from_config(&config, false),
        )
        .expect("到期目标")
        .items;
        assert_eq!(due.len(), 1, "分组强制参与时仍应校验");
        assert_eq!(
            guard_base_channels(&config, &RunScope::All),
            1,
            "强制参与的频道计入安全阀基数"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn manual_hide_waits_for_grace() {
        let now = crate::schedule::now_epoch();
        let mut candidate = candidate("channel:g/c", true, true);
        candidate.rules.stale_keep_secs = 60;
        candidate.previous_first_fail_at = Some(now - 30);
        let outcome = CandidateOutcome {
            candidate: candidate.clone(),
            measurement: Measurement::default(),
            verdict: Verdict {
                ok: false,
                reachable: false,
                reason: Reason::Unreachable,
            },
            bytes: 0,
            duration_ms: 0,
            ffprobe_skipped: false,
        };
        let decision = decide(
            std::slice::from_ref(&outcome),
            false,
            &Guard::default(),
            &probe(),
        );
        assert_eq!(decision.results[0].action, "kept", "宽限内不隐藏");
        assert_eq!(decision.hidden, 0);
        assert!(decision.manual_entries.is_empty(), "宽限内不写失败状态");

        let mut expired = outcome;
        expired.candidate.previous_first_fail_at = Some(now - 61);
        let decision = decide(&[expired], false, &Guard::default(), &probe());
        assert_eq!(decision.results[0].action, "hidden", "超过宽限后隐藏");
        assert_eq!(decision.hidden, 1);
    }

    #[test]
    fn probe_error_does_not_start_fail_clock() {
        let decision = decide(
            &[outcome(
                "channel:g/c",
                true,
                true,
                false,
                Reason::ProbeError,
            )],
            false,
            &Guard::default(),
            &probe(),
        );
        assert_eq!(decision.results[0].action, "kept");
        assert_eq!(
            decision.results[0].first_fail_at, None,
            "探测错误不得作为失败起点"
        );
    }

    #[test]
    fn manual_probe_error_does_not_hide() {
        let decision = decide(
            &[outcome(
                "channel:g/c",
                true,
                true,
                false,
                Reason::ProbeError,
            )],
            false,
            &Guard::default(),
            &probe(),
        );
        assert_eq!(decision.results[0].action, "kept");
        assert!(decision.manual_entries.is_empty(), "探测错误不改手工状态");
    }

    #[test]
    fn manual_success_clears_hidden_state() {
        let decision = decide(
            &[outcome("channel:g/c", true, true, true, Reason::Pass)],
            false,
            &Guard::default(),
            &probe(),
        );
        assert_eq!(decision.results[0].action, "kept");
        assert!(decision.manual_entries[0].2.ok());
    }

    #[test]
    fn removed_channel_result_is_not_written() {
        let mut config = config_with_sync_channel();
        config.groups.clear();
        let mut results = vec![QualityResult {
            gid: "g".into(),
            cid: "c".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            url_hash: url_hash_hex("http://up/live.m3u8"),
            action: "admitted".into(),
            ok: true,
            ..QualityResult::default()
        }];
        revalidate_results(&config, &mut results);
        assert!(results.is_empty(), "频道已删除时不写 admitted 结果");
    }

    #[test]
    fn disabled_source_result_is_marked_skipped() {
        let mut config = config_with_sync_channel();
        config.playlist.sources[0].enabled = false;
        let mut results = vec![QualityResult {
            gid: "g".into(),
            cid: "c".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            url_hash: url_hash_hex("http://up/live.m3u8"),
            action: "admitted".into(),
            ok: true,
            ..QualityResult::default()
        }];
        revalidate_results(&config, &mut results);
        assert_eq!(results[0].action, "skipped");
        assert_eq!(results[0].reason, "source_changed");
    }

    #[test]
    fn budget_reached_at_ninety_percent() {
        assert!(!budget_reached(0, 0), "0 表示不限制");
        assert!(!budget_reached(89, 100));
        assert!(budget_reached(90, 100));
    }

    #[test]
    fn time_budget_limits_run() {
        let started = Instant::now();
        assert!(!time_budget_reached(started, 0), "0 表示不限制");
        assert!(!time_budget_reached(started, 3600));
        let expired = Instant::now() - Duration::from_secs(11);
        assert!(time_budget_reached(expired, 10));
    }

    #[test]
    fn guard_ignores_manual_and_probe_errors_in_denominator() {
        let guard = Guard {
            enabled: true,
            max_remove_ratio: 0.5,
            min_remove_count: 10,
            base_channels: 0,
        };
        let mut outcomes: Vec<_> = (0..100)
            .map(|i| outcome(&format!("channel:g/c{i}"), true, false, true, Reason::Pass))
            .collect();
        outcomes.extend((0..10).map(|i| {
            outcome(
                &format!("sync:s1:c{i}"),
                false,
                false,
                false,
                Reason::Unreachable,
            )
        }));
        assert!(
            decide(&outcomes, false, &guard, &probe()).paused,
            "手工频道不得稀释比例"
        );

        let mut outcomes: Vec<_> = (0..90)
            .map(|i| {
                outcome(
                    &format!("sync:s1:e{i}"),
                    false,
                    false,
                    false,
                    Reason::ProbeError,
                )
            })
            .collect();
        outcomes.extend((0..10).map(|i| {
            outcome(
                &format!("sync:s1:c{i}"),
                false,
                false,
                false,
                Reason::Unreachable,
            )
        }));
        assert!(
            decide(&outcomes, false, &guard, &probe()).paused,
            "探测错误不得稀释比例"
        );
    }

    #[test]
    fn measure_only_does_not_overwrite_sync_results() {
        let outcomes = vec![
            outcome("sync:s1:c", false, false, false, Reason::Unreachable),
            outcome("channel:g/c", true, true, false, Reason::Unreachable),
        ];
        let decision = decide(&outcomes, true, &Guard::default(), &probe());
        assert!(
            decision
                .results
                .iter()
                .all(|result| result.scope == "manual"),
            "仅测量不得覆盖同步准入结果"
        );
        assert_eq!(decision.results.len(), 1);
        assert!(decision.manual_entries.is_empty(), "仅测量不改手工状态");
    }

    #[test]
    fn pinned_sync_channel_is_kept_not_removed() {
        let mut outcomes = vec![outcome(
            "sync:s1:c",
            false,
            false,
            false,
            Reason::Unreachable,
        )];
        outcomes[0].candidate.sync_follow = false;
        let guard = Guard {
            enabled: true,
            max_remove_ratio: 0.5,
            min_remove_count: 1,
            base_channels: 0,
        };
        let decision = decide(&outcomes, false, &guard, &probe());
        assert!(decision.removals.is_empty(), "固定频道不得移出");
        assert_eq!(decision.removed, 0);
        assert_eq!(decision.results[0].action, "kept");
        assert!(!decision.paused, "固定频道失败不计入安全阀");
    }

    #[test]
    fn candidate_headers_include_user_agent() {
        let mut group = Group::default();
        group
            .extra
            .insert("user_agent".into(), json!("GroupUA/1.0"));
        group.headers = vec![json!({ "name": "X-Group", "value": "yes" })];
        let mut channel = Channel::default();
        channel
            .extra
            .insert("user_agent".into(), json!("ChannelUA/2.0"));
        channel.headers = vec![json!({ "name": "X-Channel", "value": "yes" })];
        let headers = candidate_headers(&group, &channel);
        assert!(headers.iter().any(
            |(name, value)| name.eq_ignore_ascii_case("user-agent") && value == "ChannelUA/2.0"
        ));
        assert!(headers.iter().any(|(name, _)| name == "X-Group"));
        assert!(headers.iter().any(|(name, _)| name == "X-Channel"));
    }

    #[test]
    fn paused_url_change_is_not_probed_on_old_url() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/new.m3u8"),
                action: "removal_paused".into(),
                reason: "unreachable".into(),
                ..QualityResult::default()
            })
            .expect("写结果");
        let config = config_with_sync_channel();
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &ProbeSignature::from_config(&config, false),
        )
        .expect("到期目标")
        .items;
        assert!(due.is_empty(), "暂停的新地址尚不应按旧地址重测");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn manual_due_targets_ignores_result_for_old_url() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let mut config = Config::default();
        config.quality.enabled = true;
        config.groups.push(Group {
            id: "g".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "c".into(),
                url: "http://up/a.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        store
            .upsert(&QualityResult {
                key: "channel:g/c".into(),
                scope: "manual".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/old.m3u8"),
                action: "kept".into(),
                next_check_at: 9_999_999_999,
                first_fail_at: Some(5),
                ..QualityResult::default()
            })
            .expect("写结果");
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            true,
            &ProbeSignature::from_config(&config, false),
        )
        .expect("到期目标")
        .items;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].cid, "c");
        assert_eq!(due[0].previous_first_fail_at, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn manual_run_includes_not_due_results() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let config = config_with_sync_channel();
        let probe = ProbeSignature::from_config(&config, false);
        let rules = effective_rules(&config, &config.groups[0], &config.groups[0].channels[0]);
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/live.m3u8"),
                action: "removed".into(),
                next_check_at: 9_999_999_999,
                rule_hash: rule_hash(&rules, &probe),
                ..QualityResult::default()
            })
            .expect("写结果");
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &probe,
        )
        .expect("到期目标")
        .items;
        assert!(due.is_empty(), "未到期不进入周期校验");
        let forced = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            true,
            &probe,
        )
        .expect("手动目标")
        .items;
        assert_eq!(forced.len(), 1, "手动校验忽略下次检查时间");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_rule_hash_makes_channel_due() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/live.m3u8"),
                action: "admitted".into(),
                next_check_at: 9_999_999_999,
                rule_hash: "stale".into(),
                ..QualityResult::default()
            })
            .expect("写结果");
        let config = config_with_sync_channel();
        let probe = ProbeSignature::from_config(&config, false);
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &probe,
        )
        .expect("到期目标")
        .items;
        assert_eq!(due.len(), 1, "哈希不一致必须到期");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn matching_rule_hash_keeps_channel_not_due() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let config = config_with_sync_channel();
        let probe = ProbeSignature::from_config(&config, false);
        let rules = effective_rules(&config, &config.groups[0], &config.groups[0].channels[0]);
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/live.m3u8"),
                action: "admitted".into(),
                next_check_at: 9_999_999_999,
                rule_hash: rule_hash(&rules, &probe),
                ..QualityResult::default()
            })
            .expect("写结果");
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &probe,
        )
        .expect("到期目标")
        .items;
        assert!(due.is_empty(), "哈希一致且未到期时跳过");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn manual_run_ignores_rule_hash() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/live.m3u8"),
                action: "admitted".into(),
                next_check_at: 9_999_999_999,
                rule_hash: "stale".into(),
                ..QualityResult::default()
            })
            .expect("写结果");
        let config = config_with_sync_channel();
        let probe = ProbeSignature::from_config(&config, false);
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            true,
            &probe,
        )
        .expect("手动目标")
        .items;
        assert_eq!(due.len(), 1, "手动运行忽略到期与哈希");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn manual_run_retests_paused_channels_first() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let mut config = config_with_sync_channel();
        config.groups[0].channels.push(Channel {
            id: "c2".into(),
            url: "http://up/other.m3u8".into(),
            source_id: "s1".into(),
            source_key: "c2".into(),
            ..Channel::default()
        });
        let probe = ProbeSignature::from_config(&config, false);
        let group = &config.groups[0];
        let rules_paused = effective_rules(&config, group, &group.channels[0]);
        let rules_ok = effective_rules(&config, group, &group.channels[1]);
        store
            .upsert(&QualityResult {
                key: "sync:s1:c2".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c2".into(),
                gid: "g".into(),
                cid: "c2".into(),
                url_hash: url_hash_hex("http://up/other.m3u8"),
                action: "admitted".into(),
                next_check_at: 0,
                rule_hash: rule_hash(&rules_ok, &probe),
                ..QualityResult::default()
            })
            .expect("写结果");
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/live.m3u8"),
                action: "removal_paused".into(),
                next_check_at: 9_999_999_999,
                rule_hash: rule_hash(&rules_paused, &probe),
                ..QualityResult::default()
            })
            .expect("写结果");
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            true,
            &probe,
        )
        .expect("手动目标")
        .items;
        assert_eq!(due.len(), 2, "手动全量包含全部频道");
        assert_eq!(due[0].key, "sync:s1:c", "上次暂停移出的频道先重测");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn add_sync_channel(config: &mut Config, id: &str, url: &str) {
        config.groups[0].channels.push(Channel {
            id: id.into(),
            url: url.into(),
            source_id: "s1".into(),
            source_key: id.into(),
            ..Channel::default()
        });
    }

    #[test]
    fn manual_run_rotates_paused_channels_by_next_check() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let mut config = config_with_sync_channel();
        add_sync_channel(&mut config, "c2", "http://up/other.m3u8");
        let probe = ProbeSignature::from_config(&config, false);
        let group = &config.groups[0];
        let rules = effective_rules(&config, group, &group.channels[0]);
        for (cid, next) in [("c", 50i64), ("c2", 100i64)] {
            store
                .upsert(&QualityResult {
                    key: format!("sync:s1:{cid}"),
                    scope: "sync".into(),
                    source_id: "s1".into(),
                    source_key: cid.into(),
                    gid: "g".into(),
                    cid: cid.into(),
                    url_hash: url_hash_hex(if cid == "c" {
                        "http://up/live.m3u8"
                    } else {
                        "http://up/other.m3u8"
                    }),
                    action: "removal_paused".into(),
                    next_check_at: next,
                    checked_at: 1,
                    rule_hash: rule_hash(&rules, &probe),
                    ..QualityResult::default()
                })
                .expect("写结果");
        }
        let first = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            true,
            &probe,
        )
        .expect("手动目标")
        .items;
        assert_eq!(first[0].key, "sync:s1:c", "更久未测的暂停频道先测");

        // 模拟 c 刚被重测，next_check_at 推到更晚。
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/live.m3u8"),
                action: "removal_paused".into(),
                next_check_at: 200,
                checked_at: 2,
                rule_hash: rule_hash(&rules, &probe),
                ..QualityResult::default()
            })
            .expect("写结果");
        let second = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            true,
            &probe,
        )
        .expect("手动目标")
        .items;
        assert_eq!(second[0].key, "sync:s1:c2", "刚测过的暂停频道让位");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn due_targets_reports_total_before_limit() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let mut config = config_with_sync_channel();
        add_sync_channel(&mut config, "c2", "http://up/other.m3u8");
        add_sync_channel(&mut config, "c3", "http://up/third.m3u8");
        let probe = ProbeSignature::from_config(&config, false);
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            1,
            false,
            true,
            &probe,
        )
        .expect("手动目标");
        assert_eq!(due.total, 3, "上限截断前统计全部到期频道");
        assert_eq!(due.items.len(), 1, "单轮上限只返回 1 个");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn measure_only_does_not_prioritize_paused_channels() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let mut config = config_with_sync_channel();
        add_sync_channel(&mut config, "c2", "http://up/other.m3u8");
        let probe = ProbeSignature::from_config(&config, false);
        let group = &config.groups[0];
        let rules = effective_rules(&config, group, &group.channels[0]);
        for (cid, action, url) in [
            ("c", "admitted", "http://up/live.m3u8"),
            ("c2", "removal_paused", "http://up/other.m3u8"),
        ] {
            store
                .upsert(&QualityResult {
                    key: format!("sync:s1:{cid}"),
                    scope: "sync".into(),
                    source_id: "s1".into(),
                    source_key: cid.into(),
                    gid: "g".into(),
                    cid: cid.into(),
                    url_hash: url_hash_hex(url),
                    action: action.into(),
                    next_check_at: 0,
                    checked_at: 1,
                    rule_hash: rule_hash(&rules, &probe),
                    ..QualityResult::default()
                })
                .expect("写结果");
        }
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            true,
            true,
            &probe,
        )
        .expect("仅测量目标")
        .items;
        assert_eq!(
            due[0].key, "sync:s1:c",
            "仅测量不写结果，不启用暂停优先排序"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_rule_hash_is_stale_once() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/live.m3u8"),
                action: "admitted".into(),
                next_check_at: 9_999_999_999,
                rule_hash: String::new(),
                ..QualityResult::default()
            })
            .expect("写结果");
        let config = config_with_sync_channel();
        let probe = ProbeSignature::from_config(&config, false);
        let due = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            0,
            false,
            false,
            &probe,
        )
        .expect("到期目标")
        .items;
        assert_eq!(due.len(), 1, "空哈希必须到期一次");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn max_channels_per_run_leaves_remainder_due() {
        let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
        let (store, tasks) = test_stores(&dir);
        let mut config = config_with_sync_channel();
        config.groups[0].channels.push(Channel {
            id: "c2".into(),
            url: "http://up/live2.m3u8".into(),
            source_id: "s1".into(),
            source_key: "c2".into(),
            ..Channel::default()
        });
        let probe = ProbeSignature::from_config(&config, false);
        let first = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            1,
            false,
            false,
            &probe,
        )
        .expect("第一轮")
        .items;
        assert_eq!(first.len(), 1, "单轮上限截断");
        let rules = effective_rules(&config, &config.groups[0], &config.groups[0].channels[0]);
        store
            .upsert(&QualityResult {
                key: "sync:s1:c".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "c".into(),
                gid: "g".into(),
                cid: "c".into(),
                url_hash: url_hash_hex("http://up/live.m3u8"),
                action: "admitted".into(),
                next_check_at: 9_999_999_999,
                rule_hash: rule_hash(&rules, &probe),
                ..QualityResult::default()
            })
            .expect("写结果");
        let second = due_targets(
            &config,
            &store,
            &tasks,
            &RunScope::All,
            100,
            1,
            false,
            false,
            &probe,
        )
        .expect("第二轮")
        .items;
        assert_eq!(second.len(), 1, "剩余频道下一轮仍到期");
        assert_eq!(second[0].cid, "c2");
        let _ = std::fs::remove_dir_all(dir);
    }
}
