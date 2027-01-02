//! 质量队列判定与提交：提交复核、guard 聚合、转移表与定向 apply。

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

use rusqlite::Transaction;

use crate::{
    config::model::{Config, PlaylistSource},
    quality::{
        admission::{rule_hash, url_hash_hex, Candidate, CandidateScope, ProbeSignature},
        engine,
        gate::Guard,
        identity::{self, PendingKind},
        queue::{
            SampleClass, SampleOutcome, SampleSummary, SlotKey, Task, TaskDisposition, TaskReport,
            TaskStats, MAX_STALE_RETRIES,
        },
        rules::{evaluate, EffectiveRules, Reason, Verdict},
        state::{Entry, RunScope},
        store::{QualityResult, QualityStore},
        task_store::{
            self, GuardScope, LedgerRow, LedgerStatus, PendingPayload, PendingRow, PendingState,
            SourceState, StoredMeasurement, TaskStore,
        },
        worker::{self, StopReason},
    },
    state::AppState,
    subscription,
};

const PENDING_PAYLOAD_VERSION: u32 = crate::quality::identity::PENDING_PAYLOAD_VERSION;

/// 单条样本的最终动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Admitted,
    Rejected,
    Removed,
    Held,
    RemovalPaused,
    Skipped,
    Kept,
    Hidden,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Rejected => "rejected",
            Self::Removed => "removed",
            Self::Held => "held",
            Self::RemovalPaused => "removal_paused",
            Self::Skipped => "skipped",
            Self::Kept => "kept",
            Self::Hidden => "hidden",
        }
    }

    fn ledger_status(self) -> LedgerStatus {
        match self {
            Self::Admitted => LedgerStatus::Admitted,
            Self::Rejected => LedgerStatus::Rejected,
            Self::Removed => LedgerStatus::Removed,
            Self::Held => LedgerStatus::Held,
            Self::RemovalPaused => LedgerStatus::RemovalPaused,
            Self::Skipped => LedgerStatus::Skipped,
            Self::Kept => LedgerStatus::Kept,
            Self::Hidden => LedgerStatus::Kept,
        }
    }
}

/// 同步候选来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncKind {
    New,
    UrlChange,
    Materialized,
}

#[derive(Debug, Clone)]
struct ResolvedSync {
    kind: SyncKind,
    candidate: Candidate,
    source: PlaylistSource,
    source_generation: u64,
    pending: Option<PendingRow>,
    payload: Option<PendingPayload>,
    existing: Option<(String, String)>,
    sync_follow: bool,
    flush: bool,
    measurement: StoredMeasurement,
    measurement_json: String,
    sample: SampleSummary,
    fingerprint: Option<String>,
    previous_attempts: u32,
}

#[derive(Debug, Clone)]
struct ResolvedManual {
    candidate: Candidate,
    previous_result: Option<QualityResult>,
    measurement: StoredMeasurement,
    sample: SampleSummary,
}

enum Validation {
    Sync(Box<ResolvedSync>),
    Manual(Box<ResolvedManual>),
    Drop(&'static str),
    MeasuredOnly,
}

#[derive(Debug, Clone)]
struct TaskIdentity {
    source_id: String,
    incarnation: String,
    generation: u64,
}

enum ScopePolicy {
    Single { held: GuardScope, base: RunScope },
    Parent { scope: RunScope },
}

struct CommitParams {
    measure_only: bool,
    single_identity: Option<TaskIdentity>,
    scope_policy: ScopePolicy,
}

impl CommitParams {
    fn base_scope(&self) -> &RunScope {
        match &self.scope_policy {
            ScopePolicy::Single { base, .. } => base,
            ScopePolicy::Parent { scope } => scope,
        }
    }
}

struct ProcessOutput {
    stats: TaskStats,
    samples: Vec<SampleSummary>,
    manual_entries: Vec<(String, String, Entry)>,
    guard_tripped: bool,
    guard_sources: Vec<String>,
}

struct ValidationCtx<'a> {
    probe: &'a ProbeSignature,
    probe_fp: &'a str,
    ffprobe_ready: bool,
    now: i64,
    measure_only: bool,
    single_identity: Option<&'a TaskIdentity>,
}

/// 提交单个准入任务。
pub async fn commit_single(
    state: &Arc<AppState>,
    task: &Task,
    samples: &[SampleSummary],
    stop: StopReason,
    now: i64,
) -> TaskReport {
    let started = Instant::now();
    if stop == StopReason::Cancelled {
        let mut stats = TaskStats::default();
        fill_probe_counts(&mut stats, samples);
        return TaskReport {
            task_id: task.task_id.clone(),
            generation: task.generation,
            disposition: TaskDisposition::Superseded,
            stats: TaskStats {
                duration_ms: elapsed_ms(started),
                ..stats
            },
            samples: Vec::new(),
            note: None,
        };
    }
    let snapshot = state.snapshot();
    let ffprobe_ready = if snapshot.quality.ffprobe {
        state.ffprobe_ready().await
    } else {
        false
    };
    let _admission = state.admission_lock.lock().await;
    if task.cancel.is_cancelled() {
        // 配置变更在等待提交锁期间取消了任务。不得把旧测量写到新配置。
        let mut stats = TaskStats::default();
        fill_probe_counts(&mut stats, samples);
        return TaskReport {
            task_id: task.task_id.clone(),
            generation: task.generation,
            disposition: TaskDisposition::Superseded,
            stats: TaskStats {
                duration_ms: elapsed_ms(started),
                ..stats
            },
            samples: Vec::new(),
            note: None,
        };
    }
    let quality_store = &state.quality_store;
    let source_filter = task.source_id.as_deref().filter(|id| !id.is_empty());
    let result = state.commit_quality_config_tx(|tx, config| {
        let mut pending = HashMap::new();
        for row in TaskStore::all_pending_tx(tx, source_filter)? {
            pending.insert(row.id, row);
        }
        let probe = ProbeSignature::from_config(config, ffprobe_ready);
        let probe_fp = worker::probe_fingerprint(&probe);
        let base_scope = match &task.slot {
            SlotKey::Source(id) if !id.is_empty() => RunScope::Source(id.clone()),
            SlotKey::Source(_) => RunScope::All,
            SlotKey::ManualChannel { gid, cid } => RunScope::Channel(gid.clone(), cid.clone()),
        };
        let base_scope = match task.source_id.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => RunScope::Source(id.to_string()),
            None => base_scope,
        };
        let params = CommitParams {
            measure_only: !config.quality.enabled,
            single_identity: task
                .source_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| TaskIdentity {
                    source_id: id.to_string(),
                    incarnation: task.incarnation.clone(),
                    generation: task.generation,
                }),
            scope_policy: ScopePolicy::Single {
                held: task.guard_scope,
                base: base_scope,
            },
        };
        let (output, dirty) = process_commit(
            tx,
            quality_store,
            config,
            samples,
            &mut pending,
            &probe,
            &probe_fp,
            ffprobe_ready,
            now,
            &params,
        )?;
        Ok((output, dirty))
    });
    match result {
        Ok(mut output) => {
            apply_guard_source_status(
                &state.sources,
                &output.guard_sources,
                output.guard_tripped,
                now,
            );
            for (gid, cid, entry) in output.manual_entries.drain(..) {
                state.quality.put(&gid, &cid, entry);
            }
            TaskReport {
                task_id: task.task_id.clone(),
                generation: task.generation,
                disposition: TaskDisposition::Done,
                stats: TaskStats {
                    duration_ms: elapsed_ms(started),
                    ..output.stats
                },
                samples: output.samples,
                note: None,
            }
        }
        Err(error) => {
            tracing::warn!(task_id = %task.task_id, %error, "准入任务提交失败");
            TaskReport {
                task_id: task.task_id.clone(),
                generation: task.generation,
                disposition: TaskDisposition::Failed,
                stats: TaskStats::default(),
                samples: Vec::new(),
                note: Some(format!("{error:#}")),
            }
        }
    }
}

/// 父运行提交结果。除报告外，给出需在源更新后重跑的源。
#[derive(Debug, Clone)]
pub struct ParentCommitOutcome {
    pub report: TaskReport,
    pub stale_sources: Vec<String>,
}

impl ParentCommitOutcome {
    fn plain(report: TaskReport) -> Self {
        Self {
            report,
            stale_sources: Vec::new(),
        }
    }
}

/// 找出检测期间源状态已变化的源。
fn stale_sources_for_samples(
    state: &AppState,
    samples: &[SampleSummary],
) -> anyhow::Result<Vec<String>> {
    let mut cache: HashMap<String, Option<SourceState>> = HashMap::new();
    let mut stale = Vec::new();
    for sample in samples {
        if sample.source_id.is_empty() {
            continue;
        }
        if !cache.contains_key(&sample.source_id) {
            let row = state.task_store.source_state(&sample.source_id)?;
            cache.insert(sample.source_id.clone(), row);
        }
        if let Some(Some(row)) = cache.get(&sample.source_id) {
            if row.incarnation != sample.incarnation || row.generation != sample.generation {
                stale.push(sample.source_id.clone());
            }
        }
    }
    stale.sort();
    stale.dedup();
    Ok(stale)
}

/// 提交一个检测父运行的全部样本，并返回需要重跑的源。
///
/// 取消与提交按 `admission_lock` 串行化。调用 `QualityQueue::cancel_parent` 的
/// 钩子与接口路由必须先持有该锁，再调用取消方法。
pub async fn commit_parent_outcome(
    state: &Arc<AppState>,
    run_id: &str,
    now: i64,
) -> ParentCommitOutcome {
    let started = Instant::now();
    let config_snapshot = state.snapshot();
    let ffprobe_ready = if config_snapshot.quality.ffprobe {
        state.ffprobe_ready().await
    } else {
        false
    };
    let _admission = state.admission_lock.lock().await;
    let Some(snapshot) = state.quality_queue.parent_snapshot(run_id, now) else {
        return ParentCommitOutcome::plain(parent_failure_report(run_id, "父运行不存在"));
    };
    if !matches!(
        snapshot.state,
        crate::quality::queue::ParentState::Active | crate::quality::queue::ParentState::Paused
    ) {
        let disposition = match snapshot.state {
            crate::quality::queue::ParentState::Queued => TaskDisposition::Yielded,
            _ => TaskDisposition::Failed,
        };
        return ParentCommitOutcome::plain(TaskReport {
            task_id: run_id.to_string(),
            generation: 0,
            disposition,
            stats: TaskStats::default(),
            samples: Vec::new(),
            note: Some("父运行未处于活动或暂停状态".to_string()),
        });
    }
    let Some(samples) = state.quality_queue.parent_done_samples(run_id) else {
        return ParentCommitOutcome::plain(parent_failure_report(run_id, "父运行样本不存在"));
    };
    if samples.is_empty() {
        return ParentCommitOutcome::plain(TaskReport {
            task_id: run_id.to_string(),
            generation: 0,
            disposition: TaskDisposition::Done,
            stats: TaskStats {
                duration_ms: elapsed_ms(started),
                ..TaskStats::default()
            },
            samples: Vec::new(),
            note: None,
        });
    }
    let stale_sources = match stale_sources_for_samples(state, &samples) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(run_id = %run_id, %error, "读取源状态失败，中止父任务提交");
            return ParentCommitOutcome::plain(parent_failure_report(
                run_id,
                &format!("读取源状态失败: {error}"),
            ));
        }
    };
    let retryable: Vec<String> = stale_sources
        .iter()
        .filter(|source_id| {
            snapshot.children.iter().any(|child| {
                matches!(&child.slot, SlotKey::Source(id) if id == *source_id)
                    && child.retries < MAX_STALE_RETRIES
            })
        })
        .cloned()
        .collect();
    let exhausted: Vec<String> = stale_sources
        .iter()
        .filter(|source_id| !retryable.contains(source_id))
        .cloned()
        .collect();
    if !exhausted.is_empty() {
        tracing::warn!(
            run_id = %run_id,
            sources = ?exhausted,
            "检测期间源版本已变化，重试次数已达上限，放弃旧结果"
        );
    }
    if !retryable.is_empty() {
        if let Err(error) = state.task_store.with_tx(|tx| {
            for source_id in &retryable {
                TaskStore::release_source_pending_due_tx(tx, source_id, now)?;
            }
            Ok(())
        }) {
            tracing::warn!(run_id = %run_id, %error, "释放重跑源待决行失败");
            return ParentCommitOutcome::plain(parent_failure_report(
                run_id,
                &format!("释放重跑源待决行失败: {error}"),
            ));
        }
        return ParentCommitOutcome {
            report: TaskReport {
                task_id: run_id.to_string(),
                generation: 0,
                disposition: TaskDisposition::Yielded,
                stats: TaskStats {
                    duration_ms: elapsed_ms(started),
                    ..TaskStats::default()
                },
                samples: Vec::new(),
                note: Some("源在检测期间更新，等待重跑".to_string()),
            },
            stale_sources: retryable,
        };
    }
    let snapshot_measure_only = snapshot.measure_only;
    let scope = snapshot.scope.clone();
    let quality_store = &state.quality_store;
    let result = state.commit_quality_config_tx(|tx, config| {
        let mut pending = HashMap::new();
        for row in TaskStore::all_pending_tx(tx, None)? {
            pending.insert(row.id, row);
        }
        let probe = ProbeSignature::from_config(config, ffprobe_ready);
        let probe_fp = worker::probe_fingerprint(&probe);
        let params = CommitParams {
            measure_only: snapshot_measure_only || !config.quality.enabled,
            single_identity: None,
            scope_policy: ScopePolicy::Parent {
                scope: scope.clone(),
            },
        };
        let (output, dirty) = process_commit(
            tx,
            quality_store,
            config,
            &samples,
            &mut pending,
            &probe,
            &probe_fp,
            ffprobe_ready,
            now,
            &params,
        )?;
        Ok((output, dirty))
    });
    match result {
        Ok(mut output) => {
            apply_guard_source_status(
                &state.sources,
                &output.guard_sources,
                output.guard_tripped,
                now,
            );
            for (gid, cid, entry) in output.manual_entries.drain(..) {
                state.quality.put(&gid, &cid, entry);
            }
            ParentCommitOutcome::plain(TaskReport {
                task_id: run_id.to_string(),
                generation: 0,
                disposition: TaskDisposition::Done,
                stats: TaskStats {
                    duration_ms: elapsed_ms(started),
                    ..output.stats
                },
                samples: output.samples,
                note: (!exhausted.is_empty()).then(|| {
                    format!(
                        "源在检测期间更新且重跑次数已达上限，已放弃旧结果: {}",
                        exhausted.join(", ")
                    )
                }),
            })
        }
        Err(error) => {
            tracing::warn!(run_id = %run_id, %error, "父任务提交失败");
            ParentCommitOutcome::plain(parent_failure_report(run_id, &format!("{error:#}")))
        }
    }
}

/// 提交一个检测父运行的全部样本。
pub async fn commit_parent(state: &Arc<AppState>, run_id: &str, now: i64) -> TaskReport {
    commit_parent_outcome(state, run_id, now).await.report
}

fn parent_failure_report(run_id: &str, note: &str) -> TaskReport {
    TaskReport {
        task_id: run_id.to_string(),
        generation: 0,
        disposition: TaskDisposition::Failed,
        stats: TaskStats::default(),
        samples: Vec::new(),
        note: Some(note.to_string()),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// 启动恢复复用：无探测 flush 指定源的 pending，并在同一事务写入结果。
pub(crate) fn startup_flush_source_tx(
    tx: &Transaction<'_>,
    config: &mut Config,
    quality_store: &QualityStore,
    source_id: &str,
    now: i64,
    ffprobe_ready: bool,
) -> anyhow::Result<usize> {
    let results = crate::quality::hooks::flush_pending_for_source_tx(
        tx,
        config,
        source_id,
        now,
        ffprobe_ready,
    )?;
    if !results.is_empty() {
        quality_store.upsert_many_tx(tx, &results)?;
    }
    Ok(results.len())
}

pub(crate) fn fill_probe_counts(stats: &mut TaskStats, samples: &[SampleSummary]) {
    let mut seen_probes: HashSet<&str> = HashSet::new();
    for sample in samples {
        match sample.class {
            SampleClass::RealProbe | SampleClass::ManualChannel | SampleClass::OrphanResult => {
                if seen_probes.insert(sample.probe_group.as_str()) {
                    stats.real_probes = stats.real_probes.saturating_add(1);
                }
            }
            SampleClass::CacheReuse => {
                stats.cache_reused = stats.cache_reused.saturating_add(1);
            }
            SampleClass::HostReuse => {
                stats.host_reused = stats.host_reused.saturating_add(1);
            }
            _ => {}
        }
    }
}

/// 在一个事务内完成样本校验、guard 计算与提交应用。
#[allow(clippy::too_many_arguments)]
fn process_commit(
    tx: &Transaction<'_>,
    quality_store: &QualityStore,
    config: &mut Config,
    samples: &[SampleSummary],
    pending: &mut HashMap<i64, PendingRow>,
    probe: &ProbeSignature,
    probe_fp: &str,
    ffprobe_ready: bool,
    now: i64,
    params: &CommitParams,
) -> anyhow::Result<(ProcessOutput, bool)> {
    let mut stats = TaskStats::default();
    fill_probe_counts(&mut stats, samples);
    let ctx = ValidationCtx {
        probe,
        probe_fp,
        ffprobe_ready,
        now,
        measure_only: params.measure_only,
        single_identity: params.single_identity.as_ref(),
    };
    let mut cleared_sources: HashSet<String> = HashSet::new();
    let mut validations = Vec::with_capacity(samples.len());
    for sample in samples {
        validations.push(validate_sample(
            tx,
            quality_store,
            config,
            sample,
            pending,
            &mut cleared_sources,
            &ctx,
        )?);
    }

    let mut paused_sources: HashSet<String> = HashSet::new();
    for validation in &validations {
        if let Validation::Sync(resolved) = validation {
            if !resolved.flush
                && resolved.kind == SyncKind::UrlChange
                && resolved.sample.outcome == SampleOutcome::ProbeError
            {
                paused_sources.insert(resolved.sample.source_id.clone());
            }
        }
    }

    let mut seen_probe_groups: HashSet<(String, String)> = HashSet::new();
    let mut tested = 0usize;
    let mut removals = 0usize;
    for validation in &validations {
        if let Validation::Sync(resolved) = validation {
            if resolved.flush || paused_sources.contains(&resolved.sample.source_id) {
                continue;
            }
            if !is_removal_candidate(resolved) {
                continue;
            }
            if resolved.sample.outcome == SampleOutcome::ProbeError
                || matches!(
                    resolved.sample.class,
                    SampleClass::LedgerVerdictReuse
                        | SampleClass::CacheReuse
                        | SampleClass::HostReuse
                )
            {
                continue;
            }
            let real_measurement = matches!(
                resolved.sample.class,
                SampleClass::RealProbe | SampleClass::LedgerMeasurementReuse
            );
            if real_measurement
                && seen_probe_groups.insert((
                    resolved.sample.source_id.clone(),
                    resolved.sample.probe_group.clone(),
                ))
            {
                tested += 1;
            }
            if real_measurement && resolved.sample.outcome == SampleOutcome::Fail {
                removals += 1;
            }
        }
    }
    let base_channels = engine::guard_base_channels(config, params.base_scope());
    let guard = Guard {
        enabled: config.quality.guard_enabled,
        max_remove_ratio: config.quality.max_remove_ratio,
        min_remove_count: usize::try_from(config.quality.min_remove_count).unwrap_or(usize::MAX),
        base_channels,
    };
    let guard_tripped = !params.measure_only
        && guard.enabled
        && tested > 0
        && removals >= guard.effective_min_remove_count(removals)
        && removals as f64 / tested as f64 >= guard.max_remove_ratio;
    let held_scope = match &params.scope_policy {
        ScopePolicy::Single { held, .. } => *held,
        ScopePolicy::Parent { scope } => {
            let distinct_sources: HashSet<&str> = validations
                .iter()
                .filter_map(|validation| match validation {
                    Validation::Sync(resolved) if !resolved.flush => {
                        (!resolved.sample.source_id.is_empty())
                            .then_some(resolved.sample.source_id.as_str())
                    }
                    _ => None,
                })
                .collect();
            if matches!(scope, RunScope::All) || distinct_sources.len() > 1 {
                GuardScope::All
            } else {
                GuardScope::Source
            }
        }
    };
    let mut guard_sources: Vec<String> = validations
        .iter()
        .filter_map(|validation| match validation {
            Validation::Sync(resolved)
                if !resolved.flush
                    && !paused_sources.contains(&resolved.sample.source_id)
                    && resolved.sample.outcome != SampleOutcome::ProbeError
                    && !resolved.sample.source_id.is_empty() =>
            {
                Some(resolved.sample.source_id.clone())
            }
            _ => None,
        })
        .collect();
    guard_sources.sort();
    guard_sources.dedup();
    // 只有触发安全阀或全量校验才更新全局记录。
    // 小范围校验不触发安全阀时，不能清除其他范围留下的告警。
    if guard_tripped || matches!(params.base_scope(), RunScope::All) {
        let tripped_at = if guard_tripped {
            now.to_string()
        } else {
            String::new()
        };
        let tripped_kind = if guard_tripped {
            crate::quality::GUARD_TRIPPED_QUALITY
        } else {
            ""
        };
        quality_store.meta_set_tx(tx, "guard_tripped_at", &tripped_at)?;
        quality_store.meta_set_tx(tx, crate::quality::GUARD_TRIPPED_KIND, tripped_kind)?;
    }
    if guard_tripped {
        tracing::warn!(
            tested,
            removals,
            max_remove_ratio = guard.max_remove_ratio,
            min_remove_count = guard.effective_min_remove_count(removals),
            base_channels,
            held_scope = held_scope.as_str(),
            "质量安全阀触发"
        );
    }

    let mut outputs = samples.to_vec();
    let mut results: Vec<QualityResult> = Vec::new();
    let mut ledgers: Vec<LedgerRow> = Vec::new();
    let mut manual_entries: Vec<(String, String, Entry)> = Vec::new();
    let mut dirty = false;
    for (index, validation) in validations.into_iter().enumerate() {
        match validation {
            Validation::Drop(reason) => {
                outputs[index].invalid = true;
                outputs[index].note = Some(reason.to_string());
            }
            Validation::MeasuredOnly => {
                stats.tested = stats.tested.saturating_add(1);
            }
            Validation::Manual(resolved) => {
                stats.tested = stats.tested.saturating_add(1);
                let result = process_manual(
                    &resolved,
                    params.measure_only,
                    probe,
                    now,
                    &mut manual_entries,
                    &mut stats,
                );
                outputs[index].gid = result.gid.clone();
                outputs[index].cid = result.cid.clone();
                results.push(result);
            }
            Validation::Sync(resolved) => {
                stats.tested = stats.tested.saturating_add(1);
                let applied_gid_cid = process_sync(
                    tx,
                    quality_store,
                    config,
                    &resolved,
                    &paused_sources,
                    guard_tripped,
                    held_scope,
                    probe,
                    probe_fp,
                    now,
                    &mut dirty,
                    &mut results,
                    &mut ledgers,
                    &mut stats,
                )?;
                if let Some((gid, cid)) = applied_gid_cid {
                    outputs[index].gid = gid;
                    outputs[index].cid = cid;
                }
                outputs[index].invalid = false;
                outputs[index].note = None;
            }
        }
    }
    if !results.is_empty() {
        quality_store.upsert_many_tx(tx, &results)?;
    }
    for row in &ledgers {
        TaskStore::ledger_put_tx(tx, row)?;
    }
    Ok((
        ProcessOutput {
            stats,
            samples: outputs,
            manual_entries,
            guard_tripped,
            guard_sources,
        },
        dirty,
    ))
}

/// 把 guard 结果写入源状态缓存。触发时标记受影响源，恢复时清除旧标记。
fn apply_guard_source_status(
    sources: &crate::source_cache::SourceCache,
    source_ids: &[String],
    tripped: bool,
    now: i64,
) {
    if source_ids.is_empty() {
        return;
    }
    let existing = sources.statuses();
    for source_id in source_ids {
        if tripped {
            let already = existing.get(source_id).is_some_and(|status| {
                status.gate_paused
                    && status.gate_pause_reason == "guard"
                    && status.gate_phase == "paused"
            });
            if already {
                continue;
            }
            sources.update_status(source_id, |status| {
                status.gate_phase = "paused".into();
                status.gate_paused = true;
                status.gate_pause_reason = "guard".into();
                status.gate_last_at = u64::try_from(now).unwrap_or(0);
            });
        } else {
            let pending = existing
                .get(source_id)
                .is_some_and(|status| status.gate_paused && status.gate_pause_reason == "guard");
            if !pending {
                continue;
            }
            sources.update_status(source_id, |status| {
                if status.gate_paused && status.gate_pause_reason == "guard" {
                    status.gate_paused = false;
                    status.gate_pause_reason.clear();
                    if status.gate_phase == "paused" {
                        status.gate_phase.clear();
                    }
                }
            });
        }
    }
}

fn is_removal_candidate(resolved: &ResolvedSync) -> bool {
    match resolved.kind {
        SyncKind::New => false,
        SyncKind::UrlChange => true,
        SyncKind::Materialized => resolved.sync_follow,
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_sample(
    tx: &Transaction<'_>,
    quality_store: &QualityStore,
    config: &Config,
    sample: &SampleSummary,
    pending: &mut HashMap<i64, PendingRow>,
    cleared_sources: &mut HashSet<String>,
    ctx: &ValidationCtx<'_>,
) -> anyhow::Result<Validation> {
    let manual = matches!(&sample.slot, SlotKey::ManualChannel { .. })
        || sample.class == SampleClass::ManualChannel
        || (sample.source_id.is_empty()
            && sample.pending_id.is_none()
            && sample.candidate_fingerprint.is_none());
    if manual {
        return validate_manual(tx, quality_store, config, sample, ctx);
    }
    if ctx.measure_only {
        return Ok(Validation::MeasuredOnly);
    }
    if sample.class == SampleClass::OrphanResult {
        return validate_orphan_result(tx, quality_store, config, sample, ctx);
    }
    match sample.pending_id {
        Some(pending_id) => validate_pending(
            tx,
            quality_store,
            config,
            sample,
            pending_id,
            pending,
            cleared_sources,
            ctx,
        ),
        None => validate_materialized(
            tx,
            quality_store,
            config,
            sample,
            pending,
            cleared_sources,
            ctx,
        ),
    }
}

fn validate_manual(
    tx: &Transaction<'_>,
    quality_store: &QualityStore,
    config: &Config,
    sample: &SampleSummary,
    ctx: &ValidationCtx<'_>,
) -> anyhow::Result<Validation> {
    let Some(group) = config.group(&sample.gid) else {
        return Ok(Validation::Drop("channel_missing"));
    };
    let Some(channel) = group
        .channels
        .iter()
        .find(|channel| channel.id == sample.cid)
    else {
        return Ok(Validation::Drop("channel_missing"));
    };
    if !channel.source_id.is_empty() {
        return Ok(Validation::Drop("channel_moved"));
    }
    let current_url_hash = url_hash_hex(&channel.url);
    if sample.url_hash != current_url_hash {
        return Ok(Validation::Drop("url_changed"));
    }
    if sample.upstream_fingerprint
        != crate::quality::manual::upstream_fingerprint(config, group, channel)
    {
        return Ok(Validation::Drop("upstream_changed"));
    }
    let rules = crate::quality::rules::effective_rules(config, group, channel);
    if crate::quality::exempt::channel(config, group, channel).is_some() {
        return Ok(Validation::Drop("exempt"));
    }
    if !ctx.measure_only && !rules.enabled {
        return Ok(Validation::Drop("exempt"));
    }
    let key = format!("channel:{}/{}", group.id, channel.id);
    let previous = quality_store
        .get_tx(tx, &key)?
        .filter(|row| row.scope == "manual" && row.url_hash == current_url_hash);
    let candidate = Candidate {
        key: key.clone(),
        scope: CandidateScope::Manual,
        source_id: String::new(),
        source_key: String::new(),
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
        headers: Vec::new(),
        proxy: None,
        rules,
        url_hash: current_url_hash,
        is_url_change: false,
        sync_follow: true,
        offline_on_fail: config.offline_on_fail_for(&group.id, &channel.id),
        interval_secs: config.quality.interval_hours.saturating_mul(3_600),
        previous_first_fail_at: previous.as_ref().and_then(|row| row.first_fail_at),
    };
    let measurement = sample.measurement.clone().unwrap_or_default();
    Ok(Validation::Manual(Box::new(ResolvedManual {
        candidate,
        previous_result: previous,
        measurement,
        sample: sample.clone(),
    })))
}

#[allow(clippy::too_many_arguments)]
fn validate_pending(
    tx: &Transaction<'_>,
    quality_store: &QualityStore,
    config: &Config,
    sample: &SampleSummary,
    pending_id: i64,
    pending: &mut HashMap<i64, PendingRow>,
    cleared_sources: &mut HashSet<String>,
    ctx: &ValidationCtx<'_>,
) -> anyhow::Result<Validation> {
    let Some(row) = pending.get(&pending_id).cloned() else {
        return Ok(Validation::Drop("pending_missing"));
    };
    if row.source_id != sample.source_id {
        return Ok(Validation::Drop("source_mismatch"));
    }
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == row.source_id)
        .cloned()
    else {
        clear_source_pending(tx, pending, cleared_sources, &row.source_id)?;
        return Ok(Validation::Drop("source_missing"));
    };
    if !source.enabled || source.mode != "sync" {
        clear_source_pending(tx, pending, cleared_sources, &source.id)?;
        return Ok(Validation::Drop("source_inactive"));
    }
    let Some(state_row) = TaskStore::source_state_tx(tx, &source.id)? else {
        return Ok(Validation::Drop("source_state_missing"));
    };
    if state_row.incarnation != row.incarnation
        || state_row.incarnation != sample.incarnation
        || state_row.generation != row.generation
        || state_row.generation != sample.generation
    {
        return Ok(Validation::Drop("identity_mismatch"));
    }
    if let Some(identity) = ctx.single_identity {
        if identity.source_id == source.id
            && (identity.incarnation != state_row.incarnation
                || identity.generation != state_row.generation)
        {
            return Ok(Validation::Drop("identity_mismatch"));
        }
    }
    if row.plan_hash.is_empty() {
        return Ok(Validation::Drop("plan_hash_mismatch"));
    }
    let plan_hash_ok = if state_row.plan_hash.is_empty() {
        row.plan_hash == identity::plan_hash(config, &source)
    } else {
        row.plan_hash == state_row.plan_hash
    };
    if !plan_hash_ok {
        return Ok(Validation::Drop("plan_hash_mismatch"));
    }
    if row.payload_version != PENDING_PAYLOAD_VERSION {
        delete_pending(tx, pending, row.id)?;
        mark_source_resync(tx, &state_row, ctx.now)?;
        return Ok(Validation::Drop("payload_version"));
    }
    let payload: PendingPayload = serde_json::from_str(&row.payload)
        .map_err(|error| anyhow::anyhow!("pending payload 解析失败: {error}"))?;
    if row.kind == PendingKind::UrlChange {
        let Some((group, channel)) =
            locate_channel_by_ids(config, &row.existing_gid, &row.existing_cid)
        else {
            delete_pending(tx, pending, row.id)?;
            return Ok(Validation::Drop("channel_missing"));
        };
        if channel.source_id != source.id {
            delete_pending(tx, pending, row.id)?;
            return Ok(Validation::Drop("channel_moved"));
        }
        if channel.source_key != row.existing_key {
            delete_pending(tx, pending, row.id)?;
            mark_source_resync(tx, &state_row, ctx.now)?;
            return Ok(Validation::Drop("admin_key_edit"));
        }
        if url_hash_hex(&channel.url) != row.existing_url_hash {
            delete_pending(tx, pending, row.id)?;
            mark_source_resync(tx, &state_row, ctx.now)?;
            return Ok(Validation::Drop("admin_url_edit"));
        }
        if !channel.sync_follow {
            delete_pending(tx, pending, row.id)?;
            return Ok(Validation::Drop("sync_follow_disabled"));
        }
        let _ = group;
    }
    if row.kind == PendingKind::New {
        let exists = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_id == source.id && channel.source_key == row.planned_key);
        if exists {
            let new_attempts = row.attempts.saturating_add(1);
            let next_due = now_after_backoff(ctx.now, new_attempts);
            TaskStore::set_pending_state_tx(
                tx,
                row.id,
                PendingState::AwaitingRetry,
                new_attempts,
                row.guard_scope,
                next_due,
                ctx.now,
            )?;
            if let Some(stored) = pending.get_mut(&row.id) {
                stored.state = PendingState::AwaitingRetry;
                stored.attempts = new_attempts;
                stored.next_due = next_due;
                stored.updated_at = ctx.now;
            }
            return Ok(Validation::Drop("duplicate_source_key"));
        }
    }
    let Some(item) =
        worker::work_item_from_payload(config, &source, &row, payload.clone(), ctx.ffprobe_ready)?
    else {
        delete_pending(tx, pending, row.id)?;
        return Ok(Validation::Drop("candidate_missing"));
    };
    if !item.candidate.sync_follow {
        delete_pending(tx, pending, row.id)?;
        return Ok(Validation::Drop("sync_follow_disabled"));
    }
    let mut candidate = item.candidate.clone();
    let kind = match row.kind {
        PendingKind::New => SyncKind::New,
        PendingKind::UrlChange => SyncKind::UrlChange,
    };
    let existing = match row.kind {
        PendingKind::UrlChange => Some((row.existing_gid.clone(), row.existing_cid.clone())),
        PendingKind::New => None,
    };
    if !candidate.rules.enabled {
        let result_key = format!("sync:{}:{}", source.id, candidate.source_key);
        let previous = quality_store.get_tx(tx, &result_key)?;
        candidate.previous_first_fail_at = previous.as_ref().and_then(|row| row.first_fail_at);
        return Ok(Validation::Sync(Box::new(ResolvedSync {
            kind,
            candidate,
            source,
            source_generation: state_row.generation,
            pending: Some(row),
            payload: Some(payload),
            existing,
            sync_follow: true,
            flush: true,
            measurement: StoredMeasurement::default(),
            measurement_json: String::new(),
            sample: sample.clone(),
            fingerprint: None,
            previous_attempts: 0,
        })));
    }
    let current_fp = item
        .candidate_fingerprint
        .clone()
        .unwrap_or_else(|| row.candidate_fingerprint.clone());
    let expected_fp = sample
        .candidate_fingerprint
        .clone()
        .unwrap_or_else(|| row.candidate_fingerprint.clone());
    if current_fp != expected_fp {
        TaskStore::reset_pending_for_reprobe_tx(
            tx,
            &source.id,
            &[(row.id, current_fp.clone())],
            ctx.now,
        )?;
        pending.remove(&row.id);
        return Ok(Validation::Drop("rule_changed"));
    }
    let ledger_row = TaskStore::ledger_get_tx(tx, &source.id, &state_row.incarnation, &current_fp)?;
    let (measurement, measurement_json) = measurement_from_ledger(sample, ledger_row.as_ref())?;
    let result_key = format!("sync:{}:{}", source.id, candidate.source_key);
    let previous = quality_store.get_tx(tx, &result_key)?;
    candidate.previous_first_fail_at = previous.as_ref().and_then(|row| row.first_fail_at);
    Ok(Validation::Sync(Box::new(ResolvedSync {
        kind,
        candidate,
        source,
        source_generation: state_row.generation,
        pending: Some(row),
        payload: Some(payload),
        existing,
        sync_follow: true,
        flush: false,
        measurement,
        measurement_json,
        sample: sample.clone(),
        fingerprint: Some(current_fp),
        previous_attempts: 0,
    })))
}

/// 孤儿结果重检：按记录重建新候选，走正常的新候选准入流程。
fn validate_orphan_result(
    tx: &Transaction<'_>,
    quality_store: &QualityStore,
    config: &Config,
    sample: &SampleSummary,
    _ctx: &ValidationCtx<'_>,
) -> anyhow::Result<Validation> {
    let key = crate::quality::schedule::sync_result_key(&sample.source_id, &sample.source_key);
    let Some(result) = quality_store.get_tx(tx, &key)? else {
        return Ok(Validation::Drop("result_missing"));
    };
    if result.scope != "sync"
        || result.source_id != sample.source_id
        || result.source_key != sample.source_key
        || result.url.trim().is_empty()
    {
        return Ok(Validation::Drop("result_mismatch"));
    }
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == sample.source_id)
        .cloned()
    else {
        return Ok(Validation::Drop("source_missing"));
    };
    if !source.enabled || source.mode != "sync" {
        return Ok(Validation::Drop("source_inactive"));
    }
    let Some(state_row) = TaskStore::source_state_tx(tx, &source.id)? else {
        return Ok(Validation::Drop("source_state_missing"));
    };
    if state_row.incarnation != sample.incarnation || state_row.generation != sample.generation {
        return Ok(Validation::Drop("identity_mismatch"));
    }
    let exists = config.groups.iter().any(|group| {
        group.channels.iter().any(|channel| {
            channel.source_id == source.id && channel.source_key == result.source_key
        })
    });
    if exists {
        return Ok(Validation::Drop("channel_exists"));
    }
    let Some((candidate, payload)) =
        crate::quality::schedule::orphan_sync_plan(config, &source, &result)
    else {
        return Ok(Validation::Drop("candidate_missing"));
    };
    let (measurement, measurement_json) = measurement_from_ledger(sample, None)?;
    let source_generation = state_row.generation;
    Ok(Validation::Sync(Box::new(ResolvedSync {
        kind: SyncKind::New,
        candidate,
        source,
        source_generation,
        pending: None,
        payload: Some(payload),
        existing: None,
        sync_follow: true,
        flush: false,
        measurement,
        measurement_json,
        sample: sample.clone(),
        fingerprint: None,
        previous_attempts: result.attempts,
    })))
}

fn validate_materialized(
    tx: &Transaction<'_>,
    quality_store: &QualityStore,
    config: &Config,
    sample: &SampleSummary,
    pending: &mut HashMap<i64, PendingRow>,
    cleared_sources: &mut HashSet<String>,
    ctx: &ValidationCtx<'_>,
) -> anyhow::Result<Validation> {
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == sample.source_id)
        .cloned()
    else {
        clear_source_pending(tx, pending, cleared_sources, &sample.source_id)?;
        return Ok(Validation::Drop("source_missing"));
    };
    if !source.enabled || source.mode != "sync" {
        clear_source_pending(tx, pending, cleared_sources, &source.id)?;
        return Ok(Validation::Drop("source_inactive"));
    }
    let Some(state_row) = TaskStore::source_state_tx(tx, &source.id)? else {
        return Ok(Validation::Drop("source_state_missing"));
    };
    if state_row.incarnation != sample.incarnation || state_row.generation != sample.generation {
        return Ok(Validation::Drop("identity_mismatch"));
    }
    let Some(group) = config.group(&sample.gid) else {
        return Ok(Validation::Drop("channel_missing"));
    };
    let Some(channel) = group
        .channels
        .iter()
        .find(|channel| channel.id == sample.cid)
    else {
        return Ok(Validation::Drop("channel_missing"));
    };
    if channel.source_id != source.id {
        return Ok(Validation::Drop("channel_moved"));
    }
    if !sample.source_key.is_empty() && channel.source_key != sample.source_key {
        return Ok(Validation::Drop("channel_key_changed"));
    }
    if !channel.sync_follow {
        clear_matching_channel_pending(tx, pending, &source.id, group.id.as_str(), channel)?;
        return Ok(Validation::Drop("sync_follow_disabled"));
    }
    let rules = crate::quality::rules::effective_rules(config, group, channel);
    if !rules.enabled {
        return Ok(Validation::Drop("exempt"));
    }
    let Some(sample_fingerprint) = sample
        .candidate_fingerprint
        .clone()
        .filter(|value| !value.is_empty())
    else {
        return Ok(Validation::Drop("fingerprint_missing"));
    };
    let mut candidate = materialized_candidate(config, &source, group, channel);
    let current_fingerprint =
        materialized_fingerprint(config, &source, &state_row, &candidate, ctx.ffprobe_ready);
    if sample_fingerprint != current_fingerprint {
        return Ok(Validation::Drop("fingerprint_mismatch"));
    }
    let cached_reuse = matches!(
        sample.class,
        SampleClass::CacheReuse | SampleClass::HostReuse
    );
    let ledger_row =
        TaskStore::ledger_get_tx(tx, &source.id, &state_row.incarnation, &current_fingerprint)?;
    if !cached_reuse {
        let Some(ledger_row) = ledger_row.as_ref() else {
            return Ok(Validation::Drop("ledger_missing"));
        };
        let current_rule_hash = rule_hash(&candidate.rules, ctx.probe);
        if ledger_row.candidate_fingerprint != current_fingerprint
            || ledger_row.source_key != candidate.source_key
            || ledger_row.url_hash != candidate.url_hash
            || ledger_row.rule_hash != current_rule_hash
            || ledger_row.probe_fingerprint != ctx.probe_fp
        {
            return Ok(Validation::Drop("ledger_mismatch"));
        }
    }
    let result_key = format!("sync:{}:{}", source.id, channel.source_key);
    let previous = quality_store.get_tx(tx, &result_key)?;
    candidate.previous_first_fail_at = previous.as_ref().and_then(|row| row.first_fail_at);
    let (measurement, measurement_json) = measurement_from_ledger(sample, ledger_row.as_ref())?;
    Ok(Validation::Sync(Box::new(ResolvedSync {
        kind: SyncKind::Materialized,
        candidate,
        source,
        source_generation: state_row.generation,
        pending: None,
        payload: None,
        existing: None,
        sync_follow: channel.sync_follow,
        flush: false,
        measurement,
        measurement_json,
        sample: sample.clone(),
        fingerprint: Some(current_fingerprint),
        previous_attempts: previous.as_ref().map_or(0, |row| row.attempts),
    })))
}

/// 由当前配置构造物化同步频道的候选。
pub(crate) fn materialized_candidate(
    config: &Config,
    source: &PlaylistSource,
    group: &crate::config::model::Group,
    channel: &crate::config::model::Channel,
) -> Candidate {
    let rules = crate::quality::rules::effective_rules(config, group, channel);
    let headers = engine::candidate_headers(group, channel);
    let proxy = config
        .proxy_for(&group.id, &channel.id)
        .or(source.proxy.as_ref())
        .cloned();
    Candidate {
        key: format!("sync:{}:{}", source.id, channel.source_key),
        scope: CandidateScope::Sync,
        source_id: source.id.clone(),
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
        headers,
        proxy,
        rules,
        url_hash: url_hash_hex(&channel.url),
        is_url_change: false,
        sync_follow: channel.sync_follow,
        offline_on_fail: config.offline_on_fail_for(&group.id, &channel.id),
        interval_secs: config.quality.interval_hours.saturating_mul(3_600),
        previous_first_fail_at: None,
    }
}

/// 物化频道候选的当前指纹。物化频道以 `source_key` 作为身份键。
pub(crate) fn materialized_fingerprint(
    config: &Config,
    source: &PlaylistSource,
    state: &SourceState,
    candidate: &Candidate,
    ffprobe_ready: bool,
) -> String {
    worker::candidate_fingerprint_for(
        &source.id,
        &state.incarnation,
        &candidate.source_key,
        candidate,
        config,
        ffprobe_ready,
    )
}

fn clear_matching_channel_pending(
    tx: &Transaction<'_>,
    pending: &mut HashMap<i64, PendingRow>,
    source_id: &str,
    gid: &str,
    channel: &crate::config::model::Channel,
) -> anyhow::Result<()> {
    let ids: Vec<i64> = pending
        .values()
        .filter(|row| {
            row.source_id == source_id
                && ((!row.existing_gid.is_empty()
                    && row.existing_gid == gid
                    && row.existing_cid == channel.id)
                    || (!row.existing_key.is_empty() && row.existing_key == channel.source_key)
                    || row.planned_key == channel.source_key)
        })
        .map(|row| row.id)
        .collect();
    for id in ids {
        delete_pending(tx, pending, id)?;
    }
    Ok(())
}

fn locate_channel_by_ids<'a>(
    config: &'a Config,
    gid: &str,
    cid: &str,
) -> Option<(
    &'a crate::config::model::Group,
    &'a crate::config::model::Channel,
)> {
    let group = config.group(gid)?;
    let channel = group.channels.iter().find(|channel| channel.id == cid)?;
    Some((group, channel))
}

fn clear_source_pending(
    tx: &Transaction<'_>,
    pending: &mut HashMap<i64, PendingRow>,
    cleared_sources: &mut HashSet<String>,
    source_id: &str,
) -> anyhow::Result<()> {
    if cleared_sources.insert(source_id.to_string()) {
        TaskStore::clear_source_pending_tx(tx, source_id)?;
    }
    pending.retain(|_, row| row.source_id != source_id);
    Ok(())
}

fn delete_pending(
    tx: &Transaction<'_>,
    pending: &mut HashMap<i64, PendingRow>,
    id: i64,
) -> anyhow::Result<()> {
    TaskStore::delete_pending_tx(tx, id)?;
    pending.remove(&id);
    Ok(())
}

fn mark_source_resync(
    tx: &Transaction<'_>,
    state_row: &SourceState,
    now: i64,
) -> anyhow::Result<()> {
    let mut updated = state_row.clone();
    updated.resync_due = now;
    updated.updated_at = now;
    TaskStore::put_source_state_tx(tx, &updated)
}

fn measurement_from_ledger(
    sample: &SampleSummary,
    ledger_row: Option<&LedgerRow>,
) -> anyhow::Result<(StoredMeasurement, String)> {
    if matches!(
        sample.class,
        SampleClass::CacheReuse | SampleClass::HostReuse
    ) {
        let stored = sample.measurement.clone().unwrap_or_default();
        let json = serde_json::to_string(&stored)?;
        return Ok((stored, json));
    }
    if let Some(stored) = sample.measurement.clone() {
        let json = serde_json::to_string(&stored)?;
        return Ok((stored, json));
    }
    if let Some(row) = ledger_row {
        if let Ok(stored) = serde_json::from_str::<StoredMeasurement>(&row.measurement) {
            return Ok((stored, row.measurement.clone()));
        }
    }
    let stored = StoredMeasurement::default();
    let json = serde_json::to_string(&stored)?;
    Ok((stored, json))
}

fn now_after_backoff(now: i64, attempts: u32) -> i64 {
    now.saturating_add(i64::try_from(task_store::retry_backoff_secs(attempts)).unwrap_or(i64::MAX))
}

fn verdict_for(
    outcome: SampleOutcome,
    rules: &EffectiveRules,
    measurement: &StoredMeasurement,
) -> Verdict {
    match outcome {
        SampleOutcome::ProbeError => Verdict {
            ok: false,
            reachable: measurement.reachable,
            reason: Reason::ProbeError,
        },
        SampleOutcome::Pass | SampleOutcome::Fail => {
            let measurement = worker::measurement_from_stored(measurement);
            let evaluated = evaluate(rules, &measurement);
            let want_ok = outcome == SampleOutcome::Pass;
            if evaluated.ok == want_ok {
                evaluated
            } else if want_ok {
                Verdict {
                    ok: true,
                    reachable: true,
                    reason: Reason::Pass,
                }
            } else {
                let reason = if evaluated.reason == Reason::Pass {
                    Reason::Unreachable
                } else {
                    evaluated.reason
                };
                Verdict {
                    ok: false,
                    reachable: evaluated.reachable,
                    reason,
                }
            }
        }
    }
}

/// 编译定向应用拒绝的原因。
fn rejection_verdict(reason: &str, reachable: bool) -> Verdict {
    let reason = match reason.trim() {
        "url_duplicate" => Reason::UrlDuplicate,
        "target_missing" => Reason::TargetMissing,
        _ => Reason::Unknown,
    };
    Verdict {
        ok: false,
        reachable,
        reason,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_result(
    candidate: &Candidate,
    probe: &ProbeSignature,
    measurement: &StoredMeasurement,
    verdict: &Verdict,
    action: Action,
    measured_at: i64,
    cached: bool,
    preserve_first_fail: bool,
    source_generation: u64,
    attempts: u32,
    guard_scope: &str,
    next_check_at: i64,
    now: i64,
) -> QualityResult {
    let quick_reason = verdict.reason.as_str();
    let key = match candidate.scope {
        CandidateScope::Manual => format!("channel:{}/{}", candidate.gid, candidate.cid),
        CandidateScope::Sync => format!("sync:{}:{}", candidate.source_id, candidate.source_key),
    };
    let first_fail_at = if verdict.ok {
        None
    } else if preserve_first_fail || verdict.reason == Reason::ProbeError {
        candidate.previous_first_fail_at
    } else {
        candidate.previous_first_fail_at.or(Some(now))
    };
    QualityResult {
        key,
        scope: match candidate.scope {
            CandidateScope::Manual => "manual".into(),
            CandidateScope::Sync => "sync".into(),
        },
        source_id: candidate.source_id.clone(),
        source_key: candidate.source_key.clone(),
        gid: candidate.gid.clone(),
        cid: candidate.cid.clone(),
        name: candidate.name.clone(),
        target_group: candidate.target_group.clone(),
        url_hash: candidate.url_hash.clone(),
        action: action.as_str().into(),
        reason: quick_reason.into(),
        ok: verdict.ok,
        delay_ms: measurement
            .delay_ms
            .map(|value| u32::try_from(value).unwrap_or(u32::MAX)),
        speed_kib: measurement
            .speed_mib
            .map(|speed| (speed * 1024.0).clamp(0.0, u32::MAX as f64) as u32),
        width: measurement
            .width
            .map(|value| u16::try_from(value).unwrap_or(u16::MAX)),
        height: measurement
            .height
            .map(|value| u16::try_from(value).unwrap_or(u16::MAX)),
        http_status: measurement.http_status,
        checked_at: now,
        next_check_at,
        first_fail_at,
        rule_hash: rule_hash(&candidate.rules, probe),
        run_id: String::new(),
        updated_at_ms: 0,
        url: candidate.url.clone(),
        measured_at,
        cached,
        source_generation,
        attempts,
        guard_scope: guard_scope.to_string(),
        source_name: candidate.source_name.clone(),
        source_group: candidate.source_group.clone(),
        tvg_id: candidate.tvg_id.clone(),
    }
}

fn process_manual(
    resolved: &ResolvedManual,
    measure_only: bool,
    probe: &ProbeSignature,
    now: i64,
    manual_entries: &mut Vec<(String, String, Entry)>,
    stats: &mut TaskStats,
) -> QualityResult {
    let candidate = &resolved.candidate;
    let sample = &resolved.sample;
    let measurement = &resolved.measurement;
    let verdict = verdict_for(sample.outcome, &candidate.rules, measurement);
    let interval_secs = i64::try_from(candidate.interval_secs).unwrap_or(i64::MAX);
    let measured_at = if sample.measured_at != 0 {
        sample.measured_at
    } else {
        now
    };
    let cached = matches!(
        sample.class,
        SampleClass::CacheReuse | SampleClass::HostReuse | SampleClass::LedgerVerdictReuse
    );
    let prev_attempts = resolved
        .previous_result
        .as_ref()
        .map_or(0, |row| row.attempts);
    let preserve_hidden = !measure_only
        && sample.outcome == SampleOutcome::ProbeError
        && resolved.previous_result.as_ref().is_some_and(|row| {
            row.action == "hidden"
                && !row.ok
                && !matches!(row.reason.as_str(), "probe_error" | "unknown")
        });
    let (action, attempts, next_check_at, update_entry) = if measure_only {
        (
            Action::Kept,
            0,
            measured_at.saturating_add(interval_secs),
            false,
        )
    } else if sample.outcome == SampleOutcome::ProbeError {
        let attempts = prev_attempts.saturating_add(1);
        (
            if preserve_hidden {
                Action::Hidden
            } else {
                Action::Kept
            },
            attempts,
            now_after_backoff(now, attempts),
            false,
        )
    } else if sample.outcome == SampleOutcome::Pass {
        (
            Action::Kept,
            0,
            measured_at.saturating_add(interval_secs),
            true,
        )
    } else {
        let attempts = prev_attempts.saturating_add(1);
        let hide = engine::manual_hide_due(candidate, now);
        (
            if hide { Action::Hidden } else { Action::Kept },
            attempts,
            now_after_backoff(now, attempts),
            hide,
        )
    };
    if action == Action::Hidden {
        stats.hidden = stats.hidden.saturating_add(1);
    }
    if update_entry {
        let measurement = worker::measurement_from_stored(measurement);
        let outcome = crate::quality::gate::CandidateOutcome {
            candidate: candidate.clone(),
            measurement,
            verdict,
            bytes: 0,
            duration_ms: 0,
            ffprobe_skipped: false,
        };
        manual_entries.push((
            candidate.gid.clone(),
            candidate.cid.clone(),
            engine::entry_for(candidate, &outcome, now),
        ));
    }
    let mut result = build_result(
        candidate,
        probe,
        measurement,
        &verdict,
        action,
        measured_at,
        cached,
        cached,
        0,
        attempts,
        "source",
        next_check_at,
        now,
    );
    if preserve_hidden {
        if let Some(previous) = resolved.previous_result.as_ref() {
            result.reason = previous.reason.clone();
            result.first_fail_at = previous.first_fail_at;
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn process_sync(
    tx: &Transaction<'_>,
    quality_store: &QualityStore,
    config: &mut Config,
    resolved: &ResolvedSync,
    paused_sources: &HashSet<String>,
    guard_tripped: bool,
    held_scope: GuardScope,
    probe: &ProbeSignature,
    probe_fp: &str,
    now: i64,
    dirty: &mut bool,
    results: &mut Vec<QualityResult>,
    ledgers: &mut Vec<LedgerRow>,
    stats: &mut TaskStats,
) -> anyhow::Result<Option<(String, String)>> {
    let sample = &resolved.sample;
    let outcome = sample.outcome;
    let is_probe_error = outcome == SampleOutcome::ProbeError;
    let is_pass = outcome == SampleOutcome::Pass;
    let prev_attempts = resolved
        .pending
        .as_ref()
        .map_or(resolved.previous_attempts, |row| row.attempts);
    let new_attempts = prev_attempts.saturating_add(1);
    let interval_secs = i64::try_from(resolved.candidate.interval_secs).unwrap_or(i64::MAX);
    let measured_at = if sample.measured_at != 0 {
        sample.measured_at
    } else {
        now
    };
    let cached = matches!(
        sample.class,
        SampleClass::LedgerVerdictReuse | SampleClass::CacheReuse | SampleClass::HostReuse
    );
    let mut candidate = resolved.candidate.clone();
    let mut applied_gid_cid: Option<(String, String)> = None;
    if resolved.flush {
        let applied = match resolved.kind {
            SyncKind::New => {
                let payload = resolved
                    .payload
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("缺少 pending 载荷"))?;
                subscription::apply_new_candidate(
                    config,
                    &resolved.source,
                    &payload.channel,
                    &payload.group,
                )?
            }
            SyncKind::UrlChange => {
                let payload = resolved
                    .payload
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("缺少 pending 载荷"))?;
                let row = resolved
                    .pending
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("缺少 pending 行"))?;
                subscription::apply_url_change(
                    config,
                    &resolved.source,
                    &row.existing_key,
                    &payload.channel,
                    &payload.group,
                )?
            }
            SyncKind::Materialized => {
                anyhow::bail!("物化频道不支持免检 flush");
            }
        };
        if !applied.applied {
            if applied.reason.is_empty() {
                anyhow::bail!("免检 flush 定向应用失败");
            }
            if let Some(row) = &resolved.pending {
                TaskStore::delete_pending_tx(tx, row.id)?;
            }
            let verdict = rejection_verdict(&applied.reason, resolved.measurement.reachable);
            let result = build_result(
                &candidate,
                probe,
                &resolved.measurement,
                &verdict,
                Action::Rejected,
                now,
                false,
                false,
                resolved.source_generation,
                new_attempts,
                "source",
                now_after_backoff(now, new_attempts),
                now,
            );
            results.push(result);
            stats.rejected = stats.rejected.saturating_add(1);
            return Ok(applied_gid_cid);
        }
        *dirty = true;
        if let Some(row) = &resolved.pending {
            TaskStore::delete_pending_tx(tx, row.id)?;
        }
        if resolved.kind == SyncKind::UrlChange {
            migrate_result_keys(tx, quality_store, &resolved.source.id, &applied.migrations)?;
        }
        candidate.gid = applied.gid.clone();
        candidate.cid = applied.cid.clone();
        applied_gid_cid = Some((applied.gid.clone(), applied.cid.clone()));
        let verdict = Verdict {
            ok: true,
            reachable: true,
            reason: Reason::Pass,
        };
        let result = build_result(
            &candidate,
            probe,
            &resolved.measurement,
            &verdict,
            Action::Admitted,
            now,
            false,
            false,
            resolved.source_generation,
            0,
            "source",
            now.saturating_add(interval_secs),
            now,
        );
        results.push(result);
        stats.admitted = stats.admitted.saturating_add(1);
        return Ok(applied_gid_cid);
    }

    let verdict = verdict_for(outcome, &candidate.rules, &resolved.measurement);
    let paused = paused_sources.contains(&sample.source_id);
    let action: Action;
    let attempts: u32;
    let next_check_at: i64;
    let mut pending_update: Option<(PendingState, u32, GuardScope, i64)> = None;
    let mut delete_pending_row = false;
    let mut apply_rejection: Option<String> = None;

    if is_probe_error {
        action = Action::Skipped;
        attempts = new_attempts;
        next_check_at = now_after_backoff(now, attempts);
        if let Some(row) = &resolved.pending {
            pending_update = Some((
                PendingState::AwaitingRetry,
                attempts,
                row.guard_scope,
                next_check_at,
            ));
        }
    } else if paused {
        if resolved.kind == SyncKind::Materialized && !resolved.sync_follow && !is_pass {
            action = Action::Kept;
            attempts = new_attempts;
            next_check_at = now_after_backoff(now, attempts);
        } else {
            action = if is_pass {
                Action::Held
            } else if resolved.kind == SyncKind::UrlChange
                || (resolved.kind == SyncKind::Materialized && resolved.sync_follow)
            {
                Action::RemovalPaused
            } else {
                Action::Held
            };
            attempts = new_attempts;
            next_check_at = now_after_backoff(now, attempts);
            if let Some(row) = &resolved.pending {
                pending_update = Some((
                    PendingState::AwaitingRetry,
                    attempts,
                    row.guard_scope,
                    next_check_at,
                ));
            }
        }
    } else if guard_tripped {
        if resolved.kind == SyncKind::Materialized && !resolved.sync_follow && !is_pass {
            action = Action::Kept;
            attempts = new_attempts;
            next_check_at = now_after_backoff(now, attempts);
        } else {
            action = if is_pass {
                Action::Held
            } else if resolved.kind == SyncKind::UrlChange
                || (resolved.kind == SyncKind::Materialized && resolved.sync_follow)
            {
                Action::RemovalPaused
            } else {
                Action::Held
            };
            attempts = new_attempts;
            next_check_at = now_after_backoff(now, attempts);
            if resolved.pending.is_some() {
                pending_update = Some((PendingState::Held, attempts, held_scope, next_check_at));
            }
        }
    } else {
        match resolved.kind {
            SyncKind::New => {
                if is_pass {
                    let payload = resolved
                        .payload
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("缺少 pending 载荷"))?;
                    let applied = subscription::apply_new_candidate(
                        config,
                        &resolved.source,
                        &payload.channel,
                        &payload.group,
                    )?;
                    if !applied.applied {
                        if applied.reason.is_empty() {
                            anyhow::bail!("新候选定向应用失败");
                        }
                        apply_rejection = Some(applied.reason.clone());
                        delete_pending_row = true;
                        action = Action::Rejected;
                        attempts = new_attempts;
                        next_check_at = now_after_backoff(now, attempts);
                    } else {
                        *dirty = true;
                        candidate.gid = applied.gid.clone();
                        candidate.cid = applied.cid.clone();
                        applied_gid_cid = Some((applied.gid, applied.cid));
                        delete_pending_row = true;
                        action = Action::Admitted;
                        attempts = 0;
                        next_check_at = measured_at.saturating_add(interval_secs);
                    }
                } else {
                    action = Action::Rejected;
                    attempts = new_attempts;
                    next_check_at = now_after_backoff(now, attempts);
                    if let Some(payload) = &resolved.payload {
                        let before_groups = config.groups.len();
                        subscription::cleanup_empty_groups(
                            config,
                            &resolved.source.id,
                            &payload.group.target,
                        );
                        if config.groups.len() != before_groups {
                            *dirty = true;
                        }
                    }
                    if let Some(row) = &resolved.pending {
                        pending_update = Some((
                            PendingState::AwaitingRetry,
                            attempts,
                            row.guard_scope,
                            next_check_at,
                        ));
                    }
                }
            }
            SyncKind::UrlChange => {
                if is_pass {
                    let payload = resolved
                        .payload
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("缺少 pending 载荷"))?;
                    let row = resolved
                        .pending
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("缺少 pending 行"))?;
                    let applied = subscription::apply_url_change(
                        config,
                        &resolved.source,
                        &row.existing_key,
                        &payload.channel,
                        &payload.group,
                    )?;
                    if !applied.applied {
                        if applied.reason.is_empty() {
                            anyhow::bail!("URL 变化定向应用失败");
                        }
                        apply_rejection = Some(applied.reason.clone());
                        delete_pending_row = true;
                        action = Action::Rejected;
                        attempts = new_attempts;
                        next_check_at = now_after_backoff(now, attempts);
                    } else {
                        *dirty = true;
                        migrate_result_keys(
                            tx,
                            quality_store,
                            &resolved.source.id,
                            &applied.migrations,
                        )?;
                        candidate.gid = applied.gid.clone();
                        candidate.cid = applied.cid.clone();
                        applied_gid_cid = Some((applied.gid, applied.cid));
                        delete_pending_row = true;
                        action = Action::Admitted;
                        attempts = 0;
                        next_check_at = measured_at.saturating_add(interval_secs);
                    }
                } else {
                    let (gid, cid) = resolved
                        .existing
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("缺少 URL 变化旧身份"))?;
                    if subscription::remove_source_channel(config, &resolved.source.id, gid, cid) {
                        *dirty = true;
                    } else {
                        anyhow::bail!("URL 变化频道移出失败");
                    }
                    delete_pending_row = true;
                    action = Action::Removed;
                    attempts = new_attempts;
                    next_check_at = now_after_backoff(now, attempts);
                }
            }
            SyncKind::Materialized => {
                if is_pass {
                    action = Action::Admitted;
                    attempts = 0;
                    next_check_at = measured_at.saturating_add(interval_secs);
                } else if !resolved.sync_follow {
                    action = Action::Kept;
                    attempts = new_attempts;
                    next_check_at = now_after_backoff(now, attempts);
                } else {
                    if subscription::remove_source_channel(
                        config,
                        &resolved.source.id,
                        &candidate.gid,
                        &candidate.cid,
                    ) {
                        *dirty = true;
                    } else {
                        anyhow::bail!("物化频道移出失败");
                    }
                    action = Action::Removed;
                    attempts = new_attempts;
                    next_check_at = now_after_backoff(now, attempts);
                }
            }
        }
    }

    if let Some(row) = &resolved.pending {
        if delete_pending_row {
            TaskStore::delete_pending_tx(tx, row.id)?;
        } else if let Some((state, attempts, guard_scope, next_due)) = pending_update {
            TaskStore::set_pending_state_tx(
                tx,
                row.id,
                state,
                attempts,
                guard_scope,
                next_due,
                now,
            )?;
        }
    }
    match action {
        Action::Admitted => stats.admitted = stats.admitted.saturating_add(1),
        Action::Removed => stats.removed = stats.removed.saturating_add(1),
        Action::Rejected => stats.rejected = stats.rejected.saturating_add(1),
        Action::Skipped => stats.skipped = stats.skipped.saturating_add(1),
        Action::Hidden => stats.hidden = stats.hidden.saturating_add(1),
        Action::Held | Action::RemovalPaused | Action::Kept => {}
    }
    let guard_scope_text = match action {
        Action::Held | Action::RemovalPaused => held_scope.as_str(),
        _ => "source",
    };
    let verdict = if let Some(reason) = apply_rejection.as_deref() {
        rejection_verdict(reason, verdict.reachable)
    } else {
        verdict
    };
    let result = build_result(
        &candidate,
        probe,
        &resolved.measurement,
        &verdict,
        action,
        measured_at,
        cached,
        cached,
        resolved.source_generation,
        attempts,
        guard_scope_text,
        next_check_at,
        now,
    );
    results.push(result);
    if !resolved.flush
        && matches!(
            sample.class,
            SampleClass::RealProbe | SampleClass::LedgerMeasurementReuse
        )
    {
        if let Some(fingerprint) = &resolved.fingerprint {
            ledgers.push(LedgerRow {
                source_id: resolved.source.id.clone(),
                incarnation: resolved.sample.incarnation.clone(),
                candidate_fingerprint: fingerprint.clone(),
                source_key: candidate.source_key.clone(),
                url_hash: candidate.url_hash.clone(),
                rule_hash: rule_hash(&candidate.rules, probe),
                probe_fingerprint: probe_fp.to_string(),
                status: action.ledger_status(),
                attempts,
                checked_at: now,
                next_check_at,
                measurement: resolved.measurement_json.clone(),
            });
        }
    }
    Ok(applied_gid_cid)
}

fn migrate_result_keys(
    tx: &Transaction<'_>,
    quality_store: &QualityStore,
    source_id: &str,
    migrations: &[(String, String)],
) -> anyhow::Result<()> {
    for (old_key, new_key) in migrations {
        if old_key == new_key {
            continue;
        }
        let old_result_key = format!("sync:{source_id}:{old_key}");
        let new_result_key = format!("sync:{source_id}:{new_key}");
        let Some(mut result) = quality_store.get_tx(tx, &old_result_key)? else {
            continue;
        };
        if quality_store.get_tx(tx, &new_result_key)?.is_none() {
            result.key = new_result_key;
            result.source_key = new_key.clone();
            quality_store.upsert_many_tx(tx, std::slice::from_ref(&result))?;
        }
        quality_store.delete_tx(tx, &old_result_key)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, path::PathBuf};

    use crate::{
        config::model::{Channel, Group, PlaylistSource, ProxyCfg, QualityOverride},
        quality::{
            engine::RunTrigger,
            identity::plan_hash,
            queue::{
                CancelFlag, DispatchedTask, ParentKind, ParentRun, ParentState, TaskKind,
                TaskReport,
            },
            worker::{build_admission_work, AdmissionWork},
        },
        subscription::{PlannedChannel, PlannedGroup},
    };
    use serde_json::json;

    struct Fixture {
        state: Arc<AppState>,
        dir: PathBuf,
        now: i64,
    }

    impl Fixture {
        fn new(mut config: Config) -> Self {
            let dir = std::env::temp_dir().join(format!("tvb-commit-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("建临时目录");
            config.cache.disk_path = dir.join("cache").to_string_lossy().into_owned();
            let state = Arc::new(
                AppState::new(
                    dir.join("tvb.db"),
                    config,
                    Arc::new(crate::logging::RingBuffer::default()),
                )
                .expect("创建测试状态"),
            );
            let now = crate::schedule::now_epoch();
            Self { state, dir, now }
        }

        fn tx<T>(
            &self,
            run: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>,
        ) -> anyhow::Result<T> {
            let mut conn = self
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction()?;
            let value = run(&tx)?;
            tx.commit()?;
            Ok(value)
        }

        /// 绕过配置联动钩子直接改内存与库内配置。
        ///
        /// 提交复核测试需要构造「钩子未处理」的配置漂移场景，
        /// 否则 Task 13 钩子会先清理 pending/账本，无法验证提交阶段复核。
        async fn update_config(&self, change: impl FnOnce(&mut Config)) {
            self.state
                .commit_quality_config_tx(|_tx, config| {
                    change(config);
                    Ok(((), true))
                })
                .expect("更新配置");
        }

        fn seed_state(&self, source_id: &str, incarnation: &str, generation: u64) -> SourceState {
            let config = self.state.snapshot();
            let source = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == source_id)
                .expect("测试源存在");
            let row = SourceState {
                source_id: source_id.to_string(),
                incarnation: incarnation.to_string(),
                generation,
                plan_hash: plan_hash(&config, source),
                resync_due: 0,
                recovery_attempts: 0,
                recovery_next_due: 0,
                updated_at: self.now,
            };
            let clone = row.clone();
            self.tx(|tx| TaskStore::put_source_state_tx(tx, &clone))
                .expect("写入源状态");
            row
        }

        fn state_row(&self, source_id: &str) -> SourceState {
            self.state
                .task_store
                .source_state(source_id)
                .expect("查询源状态")
                .expect("源状态存在")
        }

        fn seed_pending(
            &self,
            source_id: &str,
            rows: &[crate::quality::task_store::NewPending],
        ) -> Vec<PendingRow> {
            let source_id = source_id.to_string();
            self.tx(|tx| TaskStore::replace_source_pending_tx(tx, &source_id, rows))
                .expect("写入 pending");
            self.state
                .task_store
                .pending_for_source(source_id.as_str())
                .expect("查询 pending")
        }

        fn put_ledger(&self, row: &LedgerRow) {
            let row = row.clone();
            self.tx(|tx| TaskStore::ledger_put_tx(tx, &row))
                .expect("写入账本");
        }

        fn put_result(&self, result: &QualityResult) {
            let result = result.clone();
            self.tx(|tx| self.state.quality_store.upsert_many_tx(tx, &[result]))
                .expect("写入结果");
        }

        fn ledger(
            &self,
            source_id: &str,
            incarnation: &str,
            fingerprint: &str,
        ) -> Option<LedgerRow> {
            self.state
                .task_store
                .ledger_get(source_id, incarnation, fingerprint)
                .expect("查询账本")
        }

        fn result(&self, key: &str) -> Option<QualityResult> {
            self.state.quality_store.get(key).expect("查询结果")
        }

        fn prepare_samples(
            &self,
            state_row: &SourceState,
            rows: &[PendingRow],
            outcomes: &[SampleOutcome],
            measured_at: i64,
        ) -> Vec<SampleSummary> {
            assert_eq!(rows.len(), outcomes.len());
            let config = self.state.snapshot();
            let source = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == state_row.source_id)
                .expect("测试源存在");
            let AdmissionWork::Items(items) =
                build_admission_work(config.as_ref(), source, rows, None, false)
                    .expect("构造工作项")
            else {
                panic!("测试工作项不应需要重新同步");
            };
            let probe = ProbeSignature::from_config(config.as_ref(), false);
            let probe_fp = worker::probe_fingerprint(&probe);
            let mut samples = Vec::with_capacity(rows.len());
            for (index, (row, outcome)) in rows.iter().zip(outcomes.iter()).enumerate() {
                let item = items
                    .iter()
                    .find(|item| item.pending_id == Some(row.id))
                    .expect("对应工作项");
                let fingerprint = item.candidate_fingerprint.clone().expect("同步候选指纹");
                let stored = measurement_for(*outcome);
                let measurement_json = serde_json::to_string(&stored).expect("序列化测量");
                self.put_ledger(&LedgerRow {
                    source_id: item.candidate.source_id.clone(),
                    incarnation: state_row.incarnation.clone(),
                    candidate_fingerprint: fingerprint.clone(),
                    source_key: item.candidate.source_key.clone(),
                    url_hash: item.candidate.url_hash.clone(),
                    rule_hash: rule_hash(&item.candidate.rules, &probe),
                    probe_fingerprint: probe_fp.clone(),
                    status: LedgerStatus::Measured,
                    attempts: row.attempts,
                    checked_at: measured_at,
                    next_check_at: 0,
                    measurement: measurement_json,
                });
                samples.push(SampleSummary {
                    slot: SlotKey::Source(state_row.source_id.clone()),
                    source_id: item.candidate.source_id.clone(),
                    incarnation: state_row.incarnation.clone(),
                    generation: state_row.generation,
                    pending_id: item.pending_id,
                    candidate_fingerprint: Some(fingerprint),
                    gid: item.candidate.gid.clone(),
                    cid: item.candidate.cid.clone(),
                    source_key: item.candidate.source_key.clone(),
                    url_hash: item.candidate.url_hash.clone(),
                    upstream_fingerprint: String::new(),
                    identity_key: item.identity_key.clone(),
                    guard_scope: GuardScope::Source,
                    outcome: *outcome,
                    class: SampleClass::RealProbe,
                    measured_at,
                    attempts: row.attempts,
                    probe_group: format!("{}-{}-{}", state_row.source_id, row.planned_key, index),
                    measurement: None,
                    invalid: false,
                    note: None,
                });
            }
            samples
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn base_config() -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.probe_mode = "reachability".into();
        config.quality.interval_hours = 6;
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config
    }

    fn config_with_sources(ids: &[&str]) -> Config {
        let mut config = base_config();
        config.playlist.sources.clear();
        for id in ids {
            config.playlist.sources.push(PlaylistSource {
                id: (*id).into(),
                enabled: true,
                mode: "sync".into(),
                ..PlaylistSource::default()
            });
        }
        config
    }

    fn planned_payload(key: &str, url: &str, rule_key: &str, group_name: &str) -> PendingPayload {
        PendingPayload {
            channel: PlannedChannel {
                key: key.into(),
                id_base: format!("id-{key}"),
                name: format!("频道{key}"),
                source_name: format!("频道{key}"),
                rule_key: rule_key.into(),
                output_hidden: false,
                match_rule: String::new(),
                url: url.into(),
                source_group: group_name.into(),
                target: format!("group:{group_name}"),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            },
            group: PlannedGroup {
                original: group_name.into(),
                target: format!("group:{group_name}"),
                name: group_name.into(),
                merge_id: String::new(),
                count: 1,
                quality: None,
            },
        }
    }

    fn pending_new(
        state: &SourceState,
        key: &str,
        url: &str,
        group_name: &str,
    ) -> crate::quality::task_store::NewPending {
        let payload = planned_payload(
            key,
            url,
            &format!("url:{}", crate::naming::address_hash(url)),
            group_name,
        );
        crate::quality::task_store::NewPending {
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation: state.generation,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: key.into(),
            candidate_fingerprint: "pending-fp".into(),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: state.plan_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pending_url_change(
        state: &SourceState,
        existing_gid: &str,
        existing_cid: &str,
        existing_key: &str,
        old_url: &str,
        planned_key: &str,
        new_url: &str,
        group_name: &str,
    ) -> crate::quality::task_store::NewPending {
        let payload = planned_payload(
            planned_key,
            new_url,
            &format!("url:{}", crate::naming::address_hash(new_url)),
            group_name,
        );
        crate::quality::task_store::NewPending {
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation: state.generation,
            kind: PendingKind::UrlChange,
            existing_gid: existing_gid.into(),
            existing_cid: existing_cid.into(),
            existing_key: existing_key.into(),
            existing_url_hash: url_hash_hex(old_url),
            planned_key: planned_key.into(),
            candidate_fingerprint: "pending-fp".into(),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: state.plan_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 0,
        }
    }

    fn measurement_for(outcome: SampleOutcome) -> StoredMeasurement {
        match outcome {
            SampleOutcome::Pass => StoredMeasurement {
                reachable: true,
                probe_error: false,
                error: None,
                http_status: Some(200),
                delay_ms: Some(100),
                speed_mib: Some(5.0),
                width: Some(1280),
                height: Some(720),
                bytes: 1024,
                complete: true,
            },
            SampleOutcome::Fail => StoredMeasurement {
                reachable: false,
                probe_error: false,
                error: Some("连接失败".into()),
                http_status: None,
                delay_ms: None,
                speed_mib: None,
                width: None,
                height: None,
                bytes: 0,
                complete: true,
            },
            SampleOutcome::ProbeError => StoredMeasurement {
                reachable: false,
                probe_error: true,
                error: Some("探测超时".into()),
                http_status: None,
                delay_ms: None,
                speed_mib: None,
                width: None,
                height: None,
                bytes: 0,
                complete: false,
            },
        }
    }

    fn admission_task(
        fixture: &Fixture,
        source_id: &str,
        incarnation: &str,
        generation: u64,
    ) -> Task {
        Task::admission_sync(
            SlotKey::Source(source_id.to_string()),
            source_id,
            incarnation,
            generation,
            None,
            false,
            fixture.now,
        )
    }

    fn manual_sample(
        gid: &str,
        cid: &str,
        url: &str,
        outcome: SampleOutcome,
        measured_at: i64,
    ) -> SampleSummary {
        SampleSummary {
            slot: SlotKey::ManualChannel {
                gid: gid.to_string(),
                cid: cid.to_string(),
            },
            source_id: String::new(),
            incarnation: String::new(),
            generation: 0,
            pending_id: None,
            candidate_fingerprint: None,
            gid: gid.to_string(),
            cid: cid.to_string(),
            source_key: String::new(),
            url_hash: url_hash_hex(url),
            upstream_fingerprint: {
                let config = Config {
                    groups: vec![Group {
                        id: gid.to_string(),
                        channels: vec![Channel {
                            id: cid.to_string(),
                            url: url.to_string(),
                            ..Channel::default()
                        }],
                        ..Group::default()
                    }],
                    ..Config::default()
                };
                crate::quality::manual::upstream_fingerprint_for(&config, gid, cid)
                    .unwrap_or_default()
            },
            identity_key: String::new(),
            guard_scope: GuardScope::Source,
            outcome,
            class: SampleClass::ManualChannel,
            measured_at,
            attempts: 0,
            probe_group: format!("manual-{gid}-{cid}-{measured_at}"),
            measurement: Some(measurement_for(outcome)),
            invalid: false,
            note: None,
        }
    }

    fn register_done_parent(
        fixture: &Fixture,
        scope: RunScope,
        measure_only: bool,
        children: &[(SlotKey, TaskDisposition, Vec<SampleSummary>)],
    ) -> String {
        let queue = &fixture.state.quality_queue;
        let slots: Vec<SlotKey> = children.iter().map(|(slot, _, _)| slot.clone()).collect();
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let parent = ParentRun {
            run_id: run_id.clone(),
            trigger: RunTrigger::Schedule,
            scope,
            kind: ParentKind::Periodic,
            state: ParentState::Queued,
            cancel: CancelFlag::new(),
            created_at: fixture.now,
            started_at: None,
            finished_at: None,
            children: BTreeMap::new(),
            stats: TaskStats::default(),
            bypass_cache: false,
            include_not_due: false,
            measure_only,
        };
        queue.register_parent(parent, slots, fixture.now);
        let mut remaining: HashMap<SlotKey, (TaskDisposition, Vec<SampleSummary>)> = children
            .iter()
            .cloned()
            .map(|(slot, disposition, samples)| (slot, (disposition, samples)))
            .collect();
        for _ in 0..children.len() {
            let Some(dispatched) = queue.try_dispatch(fixture.now) else {
                break;
            };
            let task = dispatched.task;
            let (disposition, samples) = remaining
                .remove(&task.slot)
                .unwrap_or((TaskDisposition::Done, Vec::new()));
            let report = TaskReport {
                task_id: task.task_id.clone(),
                generation: task.generation,
                disposition,
                stats: TaskStats::default(),
                samples,
                note: None,
            };
            queue.finish(&task.task_id, task.generation, report, fixture.now);
        }
        run_id
    }

    async fn feed_parent(
        fixture: &Fixture,
        scope: RunScope,
        measure_only: bool,
        samples_by_slot: HashMap<SlotKey, Vec<SampleSummary>>,
    ) -> (String, TaskReport) {
        let children: Vec<(SlotKey, TaskDisposition, Vec<SampleSummary>)> = samples_by_slot
            .into_iter()
            .map(|(slot, samples)| (slot, TaskDisposition::Done, samples))
            .collect();
        let run_id = register_done_parent(fixture, scope, measure_only, &children);
        let report = commit_parent(&fixture.state, &run_id, fixture.now).await;
        (run_id, report)
    }

    fn materialized_sample(
        fixture: &Fixture,
        state: &SourceState,
        gid: &str,
        cid: &str,
        outcome: SampleOutcome,
        measured_at: i64,
        seed_ledger: bool,
    ) -> (SampleSummary, String) {
        let config = fixture.state.snapshot();
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == state.source_id)
            .expect("测试源存在");
        let group = config.group(gid).expect("测试分组存在");
        let channel = group
            .channels
            .iter()
            .find(|channel| channel.id == cid)
            .expect("测试频道存在");
        let candidate = materialized_candidate(&config, source, group, channel);
        let fingerprint = materialized_fingerprint(&config, source, state, &candidate, false);
        let stored = measurement_for(outcome);
        if seed_ledger {
            let probe = ProbeSignature::from_config(config.as_ref(), false);
            fixture.put_ledger(&LedgerRow {
                source_id: state.source_id.clone(),
                incarnation: state.incarnation.clone(),
                candidate_fingerprint: fingerprint.clone(),
                source_key: candidate.source_key.clone(),
                url_hash: candidate.url_hash.clone(),
                rule_hash: rule_hash(&candidate.rules, &probe),
                probe_fingerprint: worker::probe_fingerprint(&probe),
                status: LedgerStatus::Measured,
                attempts: 0,
                checked_at: measured_at,
                next_check_at: 0,
                measurement: serde_json::to_string(&stored).expect("序列化测量"),
            });
        }
        let sample = SampleSummary {
            slot: SlotKey::Source(state.source_id.clone()),
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation: state.generation,
            pending_id: None,
            candidate_fingerprint: Some(fingerprint.clone()),
            gid: group.id.clone(),
            cid: channel.id.clone(),
            source_key: channel.source_key.clone(),
            url_hash: candidate.url_hash.clone(),
            upstream_fingerprint: String::new(),
            identity_key: channel.source_key.clone(),
            guard_scope: GuardScope::Source,
            outcome,
            class: SampleClass::RealProbe,
            measured_at,
            attempts: 0,
            probe_group: format!("mat-{}-{}-{}", state.source_id, channel.id, measured_at),
            measurement: None,
            invalid: false,
            note: None,
        };
        (sample, fingerprint)
    }

    #[tokio::test]
    async fn commit_new_pass_adds_channel_clears_pending_and_writes_ledger() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let measured_at = fixture.now - 10;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("指纹");
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(report.stats.admitted, 1);

        let config = fixture.state.snapshot();
        let (group, channel) = config
            .groups
            .iter()
            .find_map(|group| {
                group
                    .channels
                    .iter()
                    .find(|channel| channel.source_id == "s1" && channel.source_key == "k1")
                    .map(|channel| (group, channel))
            })
            .expect("新频道已加入");
        assert_eq!(channel.url, "http://up/k1.m3u8");
        assert!(!group.id.is_empty());
        assert!(!channel.id.is_empty());

        let result = fixture.result("sync:s1:k1").expect("结果行");
        assert_eq!(result.action, "admitted");
        assert_eq!(result.measured_at, measured_at);
        assert!(!result.cached);
        assert_eq!(result.source_generation, 1);
        assert_eq!(result.attempts, 0);
        assert_eq!(result.guard_scope, "source");
        assert_eq!(result.next_check_at, measured_at + 6 * 3_600);
        assert!(result.ok);
        assert_eq!(result.gid, group.id);
        assert_eq!(result.cid, channel.id);

        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
        let ledger = fixture.ledger("s1", "inc", &fingerprint).expect("账本行");
        assert_eq!(ledger.status, LedgerStatus::Admitted);
        assert_eq!(ledger.attempts, 0);
        assert_eq!(ledger.checked_at, fixture.now);
        assert_eq!(ledger.next_check_at, measured_at + 6 * 3_600);
        let state_after = fixture.state_row("s1");
        assert_eq!(state_after.generation, 1);
        assert_eq!(state_after.plan_hash, state.plan_hash);
    }

    #[tokio::test]
    async fn commit_new_fail_sets_retry_backoff_and_keeps_channel_absent() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let measured_at = fixture.now - 5;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Fail], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("指纹");
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(
            fixture
                .state
                .snapshot()
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .all(|channel| channel.source_key != "k1"),
            "失败候选不得加入配置"
        );
        let result = fixture.result("sync:s1:k1").expect("结果行");
        assert_eq!(result.action, "rejected");
        assert!(!result.ok);
        assert_eq!(result.attempts, 1);
        assert_eq!(result.next_check_at, fixture.now + 60);
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, PendingState::AwaitingRetry);
        assert_eq!(pending[0].attempts, 1);
        assert_eq!(pending[0].next_due, fixture.now + 60);
        let ledger = fixture.ledger("s1", "inc", &fingerprint).expect("账本行");
        assert_eq!(ledger.status, LedgerStatus::Rejected);
        assert_eq!(ledger.attempts, 1);
        assert_eq!(ledger.next_check_at, fixture.now + 60);

        let second_now = fixture.now + 60;
        let second_measured = second_now - 3;
        let samples =
            fixture.prepare_samples(&state, &pending, &[SampleOutcome::Fail], second_measured);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            second_now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending[0].attempts, 2);
        assert_eq!(pending[0].next_due, second_now + 120);
        let result = fixture.result("sync:s1:k1").expect("结果行");
        assert_eq!(result.attempts, 2);
        assert_eq!(result.next_check_at, second_now + 120);
        let ledger = fixture.ledger("s1", "inc", &fingerprint).expect("账本行");
        assert_eq!(ledger.attempts, 2);
        assert_eq!(ledger.next_check_at, second_now + 120);
    }

    fn sync_group(id: &str, source_id: &str, name: &str, channels: Vec<Channel>) -> Group {
        Group {
            id: id.into(),
            name: name.into(),
            origin: "sync".into(),
            source_id: source_id.into(),
            source_group: name.into(),
            channels,
            ..Group::default()
        }
    }

    fn sync_channel(source_id: &str, id: &str, source_key: &str, url: &str, name: &str) -> Channel {
        Channel {
            id: id.into(),
            name: name.into(),
            url: url.into(),
            source_id: source_id.into(),
            source_key: source_key.into(),
            sync_follow: true,
            ..Channel::default()
        }
    }

    #[tokio::test]
    async fn commit_url_change_pass_updates_channel_key_moves_group_and_migrates_results() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel(
                "s1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "旧名",
            )],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_url_change(
                &state,
                "g1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "newkey",
                "http://up/new.m3u8",
                "新组",
            )],
        );
        fixture.put_result(&QualityResult {
            key: "sync:s1:oldkey".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "oldkey".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            name: "旧名".into(),
            action: "admitted".into(),
            ok: true,
            checked_at: fixture.now - 1000,
            measured_at: fixture.now - 1000,
            source_generation: 0,
            ..QualityResult::default()
        });
        let measured_at = fixture.now - 7;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("指纹");
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);

        let snapshot = fixture.state.snapshot();
        assert!(
            snapshot.groups.iter().all(|group| group.id != "g1"),
            "旧同步分组变空后应清理"
        );
        let (group, channel) = snapshot
            .groups
            .iter()
            .find_map(|group| {
                group
                    .channels
                    .iter()
                    .find(|channel| channel.source_id == "s1" && channel.source_key == "newkey")
                    .map(|channel| (group, channel))
            })
            .expect("URL 变化后的频道");
        assert_eq!(channel.url, "http://up/new.m3u8");
        assert_eq!(channel.name, "频道newkey");
        assert_eq!(group.name, "新组");
        assert_eq!(channel.id, "c1");

        assert!(
            fixture.result("sync:s1:oldkey").is_none(),
            "旧键结果行必须迁走"
        );
        let result = fixture.result("sync:s1:newkey").expect("新键结果行");
        assert_eq!(result.action, "admitted");
        assert_eq!(result.measured_at, measured_at);
        assert_eq!(result.next_check_at, measured_at + 6 * 3_600);
        assert_eq!(result.gid, group.id);
        assert_eq!(result.cid, channel.id);
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
        let ledger = fixture.ledger("s1", "inc", &fingerprint).expect("账本行");
        assert_eq!(ledger.status, LedgerStatus::Admitted);
        assert_eq!(ledger.source_key, "newkey");
        assert_eq!(ledger.url_hash, url_hash_hex("http://up/new.m3u8"));
    }

    #[tokio::test]
    async fn commit_url_change_fail_removes_channel_and_clears_pending() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel(
                "s1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "旧名",
            )],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_url_change(
                &state,
                "g1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "newkey",
                "http://up/new.m3u8",
                "新组",
            )],
        );
        let measured_at = fixture.now - 3;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Fail], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("指纹");
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_key != "oldkey" && channel.source_key != "newkey"));
        let result = fixture.result("sync:s1:newkey").expect("移除结果");
        assert_eq!(result.action, "removed");
        assert_eq!(result.attempts, 1);
        assert_eq!(result.next_check_at, fixture.now + 60);
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
        let ledger = fixture.ledger("s1", "inc", &fingerprint).expect("账本行");
        assert_eq!(ledger.status, LedgerStatus::Removed);
        assert_eq!(ledger.attempts, 1);
        assert_eq!(ledger.next_check_at, fixture.now + 60);
    }

    #[tokio::test]
    async fn commit_url_change_probe_error_pauses_source_membership() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel(
                "s1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "旧名",
            )],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[
                pending_url_change(
                    &state,
                    "g1",
                    "c1",
                    "oldkey",
                    "http://up/old.m3u8",
                    "newkey",
                    "http://up/new.m3u8",
                    "新组",
                ),
                pending_new(&state, "k2", "http://up/k2.m3u8", "组二"),
            ],
        );
        let url_row = rows
            .iter()
            .find(|row| row.kind == PendingKind::UrlChange)
            .unwrap()
            .clone();
        let new_row = rows
            .iter()
            .find(|row| row.kind == PendingKind::New)
            .unwrap()
            .clone();
        let ordered = [url_row.clone(), new_row.clone()];
        let measured_at = fixture.now - 4;
        let samples = fixture.prepare_samples(
            &state,
            &ordered,
            &[SampleOutcome::ProbeError, SampleOutcome::Pass],
            measured_at,
        );
        let url_fp = samples[0].candidate_fingerprint.clone().expect("指纹");
        let new_fp = samples[1].candidate_fingerprint.clone().expect("指纹");
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);

        let snapshot = fixture.state.snapshot();
        assert_eq!(snapshot.groups.len(), 1, "不得新增分组");
        let channel = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.source_key == "oldkey")
            .expect("旧频道保留");
        assert_eq!(channel.url, "http://up/old.m3u8");
        assert!(snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_key != "k2" && channel.source_key != "newkey"));

        let url_result = fixture.result("sync:s1:newkey").expect("URL 变化结果");
        assert_eq!(url_result.action, "skipped");
        assert_eq!(url_result.reason, "probe_error");
        assert_eq!(url_result.attempts, 1);
        assert_eq!(url_result.next_check_at, fixture.now + 60);
        let new_result = fixture.result("sync:s1:k2").expect("新候选结果");
        assert_eq!(new_result.action, "held");
        assert_eq!(new_result.attempts, 1);
        assert_eq!(new_result.next_check_at, fixture.now + 60);

        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 2);
        for row in &pending {
            assert_eq!(row.state, PendingState::AwaitingRetry);
            assert_eq!(row.attempts, 1);
            assert_eq!(row.next_due, fixture.now + 60);
            assert_eq!(row.guard_scope, GuardScope::Source);
        }
        assert_eq!(
            fixture.ledger("s1", "inc", &url_fp).expect("账本").status,
            LedgerStatus::Skipped
        );
        assert_eq!(
            fixture.ledger("s1", "inc", &new_fp).expect("账本").status,
            LedgerStatus::Held
        );
    }

    #[tokio::test]
    async fn commit_new_probe_error_skips_only_that_candidate() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[
                pending_new(&state, "k1", "http://up/k1.m3u8", "组一"),
                pending_new(&state, "k2", "http://up/k2.m3u8", "组二"),
            ],
        );
        let measured_at = fixture.now - 6;
        let samples = fixture.prepare_samples(
            &state,
            &rows,
            &[SampleOutcome::ProbeError, SampleOutcome::Pass],
            measured_at,
        );
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let snapshot = fixture.state.snapshot();
        let keys: Vec<&str> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .map(|channel| channel.source_key.as_str())
            .collect();
        assert_eq!(keys, vec!["k2"]);
        let skipped = fixture.result("sync:s1:k1").expect("跳过结果");
        assert_eq!(skipped.action, "skipped");
        assert_eq!(skipped.reason, "probe_error");
        assert_eq!(skipped.attempts, 1);
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].planned_key, "k1");
        assert_eq!(pending[0].state, PendingState::AwaitingRetry);
        assert_eq!(pending[0].attempts, 1);
        assert_eq!(pending[0].next_due, fixture.now + 60);
        assert_eq!(
            fixture.result("sync:s1:k2").expect("通过结果").action,
            "admitted"
        );
    }

    #[tokio::test]
    async fn commit_guard_trip_holds_without_membership_changes() {
        let mut config = base_config();
        config.quality.min_remove_count = 5;
        let channels: Vec<Channel> = (0..10)
            .map(|index| {
                sync_channel(
                    "s1",
                    &format!("c{index}"),
                    &format!("k{index}"),
                    &format!("http://up/old{index}.m3u8"),
                    &format!("频道{index}"),
                )
            })
            .collect();
        config.groups.push(sync_group("g1", "s1", "体育", channels));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let pending_rows: Vec<_> = (0..10)
            .map(|index| {
                pending_url_change(
                    &state,
                    "g1",
                    &format!("c{index}"),
                    &format!("k{index}"),
                    &format!("http://up/old{index}.m3u8"),
                    &format!("k{index}"),
                    &format!("http://up/new{index}.m3u8"),
                    "体育",
                )
            })
            .collect();
        let rows = fixture.seed_pending("s1", &pending_rows);
        let outcomes: Vec<SampleOutcome> = (0..10)
            .map(|index| {
                if index < 6 {
                    SampleOutcome::Fail
                } else {
                    SampleOutcome::Pass
                }
            })
            .collect();
        let measured_at = fixture.now - 2;
        let samples = fixture.prepare_samples(&state, &rows, &outcomes, measured_at);
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let snapshot = fixture.state.snapshot();
        let channel = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.id == "c0")
            .expect("频道仍保留");
        assert_eq!(channel.url, "http://up/old0.m3u8", "不得应用任何成员变更");
        assert_eq!(
            snapshot
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .count(),
            10
        );
        for (index, _) in outcomes.iter().enumerate() {
            let result = fixture
                .result(&format!("sync:s1:k{index}"))
                .expect("guard 结果");
            let expected = if index < 6 { "removal_paused" } else { "held" };
            assert_eq!(result.action, expected, "第 {index} 个候选动作");
            assert_eq!(result.guard_scope, "source");
            assert_eq!(result.attempts, 1);
            assert_eq!(result.next_check_at, fixture.now + 60);
            let ledger = fixture
                .ledger(
                    "s1",
                    "inc",
                    &samples[index].candidate_fingerprint.clone().unwrap(),
                )
                .expect("账本");
            assert_eq!(
                ledger.status,
                if index < 6 {
                    LedgerStatus::RemovalPaused
                } else {
                    LedgerStatus::Held
                }
            );
            assert_eq!(ledger.attempts, 1);
        }
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 10);
        for row in &pending {
            assert_eq!(row.state, PendingState::Held);
            assert_eq!(row.guard_scope, GuardScope::Source);
            assert_eq!(row.attempts, 1);
            assert_eq!(row.next_due, fixture.now + 60);
        }
        let tripped_at = fixture
            .state
            .quality_store
            .meta_get("guard_tripped_at")
            .expect("查询 guard_tripped_at");
        assert_eq!(
            tripped_at.as_deref(),
            Some(fixture.now.to_string().as_str())
        );
        let tripped_kind = fixture
            .state
            .quality_store
            .meta_get(crate::quality::GUARD_TRIPPED_KIND)
            .expect("查询 guard_tripped_kind");
        assert_eq!(
            tripped_kind.as_deref(),
            Some(crate::quality::GUARD_TRIPPED_QUALITY)
        );
        let source_status = fixture
            .state
            .sources
            .statuses()
            .remove("s1")
            .expect("源状态存在");
        assert!(source_status.gate_paused);
        assert_eq!(source_status.gate_pause_reason, "guard");
        assert_eq!(source_status.gate_phase, "paused");

        *fixture.state.ffprobe_ready.write().await = Some(false);
        let body = crate::http::routes::quality::status(
            crate::http::ext::PanelAuth(String::new()),
            axum::extract::State(fixture.state.clone()),
        )
        .await
        .0;
        assert_eq!(body["guard"]["tripped"], json!(true));
        assert_eq!(body["guard"]["quality_tripped"], json!(true));
        assert_eq!(body["guard"]["sync_tripped"], json!(true));

        fixture
            .state
            .quality_store
            .meta_set("guard_tripped_at", "")
            .expect("重置 guard_tripped_at");
        fixture
            .state
            .quality_store
            .meta_set(crate::quality::GUARD_TRIPPED_KIND, "")
            .expect("重置 guard_tripped_kind");
        assert!(fixture.state.sources.clear_guard_pause(), "清除源暂停标记");
        let body = crate::http::routes::quality::status(
            crate::http::ext::PanelAuth(String::new()),
            axum::extract::State(fixture.state.clone()),
        )
        .await
        .0;
        assert_eq!(body["guard"]["tripped"], json!(false));
        assert_eq!(body["guard"]["quality_tripped"], json!(false));
        assert_eq!(body["guard"]["sync_tripped"], json!(false));
    }

    #[tokio::test]
    async fn all_scope_recovery_clears_guard_meta_and_source_pause() {
        let mut config = base_config();
        config.quality.min_remove_count = 1;
        config.quality.max_remove_ratio = 0.5;
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel("s1", "c1", "k1", "http://up/1.m3u8", "频道1")],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let set_tripped = || {
            fixture
                .state
                .quality_store
                .meta_set("guard_tripped_at", "123")
                .expect("写 guard_tripped_at");
            fixture
                .state
                .quality_store
                .meta_set(
                    crate::quality::GUARD_TRIPPED_KIND,
                    crate::quality::GUARD_TRIPPED_QUALITY,
                )
                .expect("写 guard_tripped_kind");
            fixture.state.sources.update_status("s1", |status| {
                status.gate_phase = "paused".into();
                status.gate_paused = true;
                status.gate_pause_reason = "guard".into();
            });
        };
        set_tripped();
        let measured_at = fixture.now - 4;
        let (sample, _fp) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            std::slice::from_ref(&sample),
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(
            fixture
                .state
                .quality_store
                .meta_get(crate::quality::GUARD_TRIPPED_KIND)
                .expect("查询 guard_tripped_kind")
                .as_deref(),
            Some(crate::quality::GUARD_TRIPPED_QUALITY),
            "小范围未触发安全阀不得清除全量告警"
        );
        let status = fixture
            .state
            .sources
            .statuses()
            .remove("s1")
            .expect("源状态");
        assert!(!status.gate_paused, "源恢复后清除 guard 暂停标记");
        assert!(status.gate_pause_reason.is_empty());

        set_tripped();
        let (sample, _fp) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        let mut map = HashMap::new();
        map.insert(SlotKey::Source("s1".into()), vec![sample]);
        let (_run_id, report) = feed_parent(&fixture, RunScope::All, false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(
            fixture
                .state
                .quality_store
                .meta_get("guard_tripped_at")
                .expect("查询 guard_tripped_at")
                .as_deref(),
            Some(""),
            "全量校验未触发安全阀时清除旧触发时间"
        );
        assert_eq!(
            fixture
                .state
                .quality_store
                .meta_get(crate::quality::GUARD_TRIPPED_KIND)
                .expect("查询 guard_tripped_kind")
                .as_deref(),
            Some(""),
            "全量校验未触发安全阀时清除旧告警"
        );
        let status = fixture
            .state
            .sources
            .statuses()
            .remove("s1")
            .expect("源状态");
        assert!(!status.gate_paused);
        assert!(status.gate_pause_reason.is_empty());
        assert_ne!(status.gate_phase, "paused");
    }

    #[tokio::test]
    async fn guard_denominator_excludes_manual_samples() {
        let mut config = base_config();
        config.quality.min_remove_count = 5;
        config.quality.max_remove_ratio = 0.75;
        let sync_channels: Vec<Channel> = (0..10)
            .map(|index| {
                sync_channel(
                    "s1",
                    &format!("c{index}"),
                    &format!("k{index}"),
                    &format!("http://up/old{index}.m3u8"),
                    &format!("频道{index}"),
                )
            })
            .collect();
        config
            .groups
            .push(sync_group("g1", "s1", "体育", sync_channels));
        let manual_channels: Vec<Channel> = (0..20)
            .map(|index| Channel {
                id: format!("m{index}"),
                name: format!("手动{index}"),
                url: format!("http://up/m{index}.m3u8"),
                ..Channel::default()
            })
            .collect();
        config.groups.push(Group {
            id: "gm".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: manual_channels,
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let pending_rows: Vec<_> = (0..10)
            .map(|index| {
                pending_url_change(
                    &state,
                    "g1",
                    &format!("c{index}"),
                    &format!("k{index}"),
                    &format!("http://up/old{index}.m3u8"),
                    &format!("k{index}"),
                    &format!("http://up/new{index}.m3u8"),
                    "体育",
                )
            })
            .collect();
        let rows = fixture.seed_pending("s1", &pending_rows);
        let measured_at = fixture.now - 3;
        let samples =
            fixture.prepare_samples(&state, &rows, &[SampleOutcome::Fail; 10], measured_at);
        let mut map = HashMap::new();
        map.insert(SlotKey::Source("s1".into()), samples);
        for index in 0..20 {
            let cid = format!("m{index}");
            map.insert(
                SlotKey::ManualChannel {
                    gid: "gm".into(),
                    cid: cid.clone(),
                },
                vec![manual_sample(
                    "gm",
                    &cid,
                    &format!("http://up/m{index}.m3u8"),
                    SampleOutcome::Pass,
                    measured_at - index,
                )],
            );
        }
        let (_run_id, report) = feed_parent(&fixture, RunScope::All, false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        for index in 0..10 {
            let result = fixture
                .result(&format!("sync:s1:k{index}"))
                .expect("先验结果");
            assert_eq!(
                result.action, "removal_paused",
                "手动通过样本不得稀释安全阀分母"
            );
        }
        let snapshot = fixture.state.snapshot();
        assert_eq!(
            snapshot
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .filter(|channel| channel.source_id == "s1")
                .count(),
            10,
            "安全阀触发时不得移出同步频道"
        );
        assert!(fixture.result("channel:gm/m0").is_some());
    }

    #[tokio::test]
    async fn guard_denominator_excludes_new_candidates() {
        let mut config = base_config();
        config.quality.min_remove_count = 5;
        config.quality.max_remove_ratio = 0.75;
        let sync_channels: Vec<Channel> = (0..10)
            .map(|index| {
                sync_channel(
                    "s1",
                    &format!("c{index}"),
                    &format!("k{index}"),
                    &format!("http://up/old{index}.m3u8"),
                    &format!("频道{index}"),
                )
            })
            .collect();
        config
            .groups
            .push(sync_group("g1", "s1", "体育", sync_channels));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let mut pending_rows: Vec<_> = (0..10)
            .map(|index| {
                pending_url_change(
                    &state,
                    "g1",
                    &format!("c{index}"),
                    &format!("k{index}"),
                    &format!("http://up/old{index}.m3u8"),
                    &format!("k{index}"),
                    &format!("http://up/new{index}.m3u8"),
                    "体育",
                )
            })
            .collect();
        pending_rows.extend((0..20).map(|index| {
            pending_new(
                &state,
                &format!("new{index}"),
                &format!("http://up/newcand{index}.m3u8"),
                &format!("新组{index}"),
            )
        }));
        let rows = fixture.seed_pending("s1", &pending_rows);
        let mut outcomes = vec![SampleOutcome::Fail; 10];
        outcomes.extend(vec![SampleOutcome::Pass; 20]);
        let measured_at = fixture.now - 3;
        let samples = fixture.prepare_samples(&state, &rows, &outcomes, measured_at);
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        for index in 0..10 {
            let result = fixture
                .result(&format!("sync:s1:k{index}"))
                .expect("URL 变化结果");
            assert_eq!(
                result.action, "removal_paused",
                "新候选通过样本不得稀释安全阀分母"
            );
        }
        for index in 0..20 {
            let result = fixture
                .result(&format!("sync:s1:new{index}"))
                .expect("新候选结果");
            assert_eq!(result.action, "held", "安全阀触发时新候选不得准入");
        }
        let snapshot = fixture.state.snapshot();
        assert_eq!(
            snapshot
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .filter(|channel| channel.source_id == "s1")
                .count(),
            10,
            "新候选未准入且旧频道未移出"
        );
    }

    #[tokio::test]
    async fn real_probe_fresh_measurement_overrides_stale_ledger() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let measured_at = fixture.now - 4;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("候选指纹");
        let fresh = StoredMeasurement {
            reachable: true,
            probe_error: false,
            error: None,
            http_status: Some(206),
            delay_ms: Some(42),
            speed_mib: Some(9.5),
            width: Some(1920),
            height: Some(1080),
            bytes: 2048,
            complete: true,
        };
        let mut sample = samples[0].clone();
        sample.measurement = Some(fresh);
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            std::slice::from_ref(&sample),
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("sync:s1:k1").expect("结果");
        assert_eq!(result.action, "admitted");
        assert_eq!(result.delay_ms, Some(42), "结果使用本次真实测量延迟");
        assert_eq!(result.speed_kib, Some(9_728), "结果使用本次真实测量速率");
        assert_eq!(result.width, Some(1920));
        assert_eq!(result.height, Some(1080));
        assert_eq!(result.http_status, Some(206));
        let ledger = fixture.ledger("s1", "inc", &fingerprint).expect("账本");
        let stored: StoredMeasurement =
            serde_json::from_str(&ledger.measurement).expect("解析账本测量");
        assert_eq!(stored.delay_ms, Some(42));
        assert_eq!(stored.speed_mib, Some(9.5));
    }

    #[tokio::test]
    async fn commit_revalidation_generation_or_plan_hash_mismatch_writes_nothing() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let measured_at = fixture.now - 5;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("指纹");
        // 代次不一致：源状态前进到 2，任务仍是 1。
        let mut bumped = state.clone();
        bumped.generation = 2;
        fixture
            .tx(|tx| TaskStore::put_source_state_tx(tx, &bumped))
            .expect("更新源状态");
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture.result("sync:s1:k1").is_none());
        assert_eq!(
            fixture
                .ledger("s1", "inc", &fingerprint)
                .expect("账本")
                .status,
            LedgerStatus::Measured
        );
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending, rows, "pending 必须保持原样");
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_key != "k1"));

        // 恢复代次，修改 pending 的 plan_hash。
        fixture
            .tx(|tx| TaskStore::put_source_state_tx(tx, &state))
            .expect("恢复源状态");
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_pending SET plan_hash = 'other-plan' WHERE id = ?1",
                    rusqlite::params![rows[0].id],
                )?;
                Ok(())
            })
            .expect("修改 plan_hash");
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture.result("sync:s1:k1").is_none());
        assert_eq!(
            fixture
                .ledger("s1", "inc", &fingerprint)
                .expect("账本")
                .status,
            LedgerStatus::Measured
        );
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending[0].plan_hash, "other-plan");
        assert_eq!(pending[0].state, PendingState::AwaitingProbe);
        assert_eq!(pending[0].attempts, 0);
    }

    #[tokio::test]
    async fn commit_revalidation_rule_change_resets_pending_and_fingerprint() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let mut row = pending_new(&state, "k1", "http://up/k1.m3u8", "组一");
        row.attempts = 2;
        let rows = fixture.seed_pending("s1", &[row]);
        let measured_at = fixture.now - 2;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let old_fp = samples[0].candidate_fingerprint.clone().expect("旧指纹");
        fixture
            .update_config(|config| {
                config.quality.rules.min_speed_mib = 2.0;
            })
            .await;
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(
            fixture.result("sync:s1:k1").is_none(),
            "规则变化不得写 verdict"
        );
        assert_eq!(
            fixture.ledger("s1", "inc", &old_fp).expect("账本").status,
            LedgerStatus::Measured
        );
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, PendingState::AwaitingRetry);
        assert_eq!(pending[0].attempts, 0);
        assert_eq!(pending[0].next_due, fixture.now);
        assert_ne!(pending[0].candidate_fingerprint, old_fp);
        assert_ne!(pending[0].candidate_fingerprint, "pending-fp");
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_key != "k1"));
    }

    fn pending_global_match_new(
        state: &SourceState,
        key: &str,
        url: &str,
        target_group: &str,
        target_name: &str,
    ) -> crate::quality::task_store::NewPending {
        let mut payload = planned_payload(key, url, key, target_name);
        payload.channel.target = format!("mgid:{target_group}");
        payload.group.target = format!("mgid:{target_group}");
        payload.group.merge_id = target_group.to_string();
        payload.group.name = target_name.to_string();
        let mut row = pending_new(state, key, url, target_name);
        row.payload = serde_json::to_string(&payload).expect("序列化载荷");
        row
    }

    fn config_with_global_target_conflict() -> Config {
        let mut config = base_config();
        config.groups.push(Group {
            id: "m1".into(),
            name: "卫生频道".into(),
            origin: "manual".into(),
            channels: vec![Channel {
                id: "m-existing".into(),
                name: "占位".into(),
                url: "http://up/k1.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        config
    }

    #[tokio::test]
    async fn commit_new_candidate_rejection_keeps_apply_reason() {
        let fixture = Fixture::new(config_with_global_target_conflict());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_global_match_new(
                &state,
                "k1",
                "http://up/k1.m3u8",
                "m1",
                "卫生频道",
            )],
        );
        let samples =
            fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], fixture.now - 2);
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("sync:s1:k1").expect("拒绝结果");
        assert_eq!(result.action, "rejected");
        assert!(!result.ok, "地址冲突必须记为失败");
        assert_eq!(result.reason, "url_duplicate");
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
    }

    #[tokio::test]
    async fn flush_rejected_candidate_records_result_reason() {
        let fixture = Fixture::new(config_with_global_target_conflict());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_global_match_new(
                &state,
                "k1",
                "http://up/k1.m3u8",
                "m1",
                "卫生频道",
            )],
        );
        fixture
            .update_config(|config| {
                let source = config
                    .playlist
                    .sources
                    .iter_mut()
                    .find(|source| source.id == "s1")
                    .unwrap();
                source.quality_channels.insert(
                    format!("url:{}", crate::naming::address_hash("http://up/k1.m3u8")),
                    false,
                );
            })
            .await;
        let samples =
            fixture.prepare_samples(&state, &rows, &[SampleOutcome::Fail], fixture.now - 2);
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("sync:s1:k1").expect("flush 拒绝结果");
        assert_eq!(result.action, "rejected");
        assert!(!result.ok);
        assert_eq!(result.reason, "url_duplicate");
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
    }

    #[tokio::test]
    async fn commit_revalidation_exempt_candidate_flushes_without_probe() {
        let mut config = base_config();
        let mut existing = sync_channel("s1", "c1", "oldkey", "http://up/old.m3u8", "旧名");
        existing.quality = Some(QualityOverride {
            enabled: Some(false),
            ..QualityOverride::default()
        });
        config
            .groups
            .push(sync_group("g1", "s1", "体育", vec![existing]));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[
                pending_new(&state, "k1", "http://up/k1.m3u8", "组一"),
                pending_url_change(
                    &state,
                    "g1",
                    "c1",
                    "oldkey",
                    "http://up/old.m3u8",
                    "newkey",
                    "http://up/new.m3u8",
                    "新组",
                ),
            ],
        );
        fixture.put_result(&QualityResult {
            key: "sync:s1:oldkey".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "oldkey".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            action: "admitted".into(),
            ok: true,
            checked_at: fixture.now - 1000,
            measured_at: fixture.now - 1000,
            ..QualityResult::default()
        });
        fixture
            .update_config(|config| {
                let source = config
                    .playlist
                    .sources
                    .iter_mut()
                    .find(|source| source.id == "s1")
                    .unwrap();
                source.quality_channels.insert(
                    format!("url:{}", crate::naming::address_hash("http://up/k1.m3u8")),
                    false,
                );
            })
            .await;
        let measured_at = fixture.now - 8;
        let samples = fixture.prepare_samples(
            &state,
            &rows,
            &[SampleOutcome::Fail, SampleOutcome::Fail],
            measured_at,
        );
        let fingerprints: Vec<String> = samples
            .iter()
            .map(|sample| sample.candidate_fingerprint.clone().unwrap())
            .collect();
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);

        let snapshot = fixture.state.snapshot();
        let keys: HashSet<&str> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .map(|channel| channel.source_key.as_str())
            .collect();
        assert!(keys.contains("k1"));
        assert!(keys.contains("newkey"));
        assert!(!keys.contains("oldkey"));
        let moved = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.source_key == "newkey")
            .expect("URL 变化 flush 已更新");
        assert_eq!(moved.url, "http://up/new.m3u8");

        for key in ["sync:s1:k1", "sync:s1:newkey"] {
            let result = fixture.result(key).expect("flush 结果");
            assert_eq!(result.action, "admitted");
            assert_eq!(result.measured_at, fixture.now);
            assert!(!result.cached);
            assert_eq!(result.attempts, 0);
            assert_eq!(result.next_check_at, fixture.now + 6 * 3_600);
            assert!(result.ok);
        }
        assert!(fixture.result("sync:s1:oldkey").is_none());
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
        for fingerprint in &fingerprints {
            let ledger = fixture
                .ledger("s1", "inc", fingerprint)
                .expect("测量行保留");
            assert_eq!(
                ledger.status,
                LedgerStatus::Measured,
                "flush 不得写账本 verdict"
            );
            assert_eq!(ledger.next_check_at, 0);
        }
        let state_after = fixture.state_row("s1");
        assert_eq!(state_after.generation, 1);
        assert_eq!(state_after.plan_hash, state.plan_hash);
    }

    #[tokio::test]
    async fn commit_revalidation_admin_url_edit_clears_pending_and_marks_resync() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel(
                "s1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "旧名",
            )],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_url_change(
                &state,
                "g1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "newkey",
                "http://up/new.m3u8",
                "新组",
            )],
        );
        let measured_at = fixture.now - 5;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("指纹");
        fixture
            .update_config(|config| {
                config.groups[0].channels[0].url = "http://up/admin.m3u8".into();
            })
            .await;
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
        let state_after = fixture.state_row("s1");
        assert_eq!(state_after.resync_due, fixture.now);
        assert_eq!(state_after.generation, 1);
        assert_eq!(
            fixture.state.snapshot().groups[0].channels[0].url,
            "http://up/admin.m3u8"
        );
        assert!(fixture.result("sync:s1:newkey").is_none());
        assert_eq!(
            fixture
                .ledger("s1", "inc", &fingerprint)
                .expect("账本")
                .status,
            LedgerStatus::Measured
        );
    }

    #[tokio::test]
    async fn commit_revalidation_duplicate_source_key_is_not_added() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel(
                "s1",
                "existing",
                "k1",
                "http://up/existing.m3u8",
                "已有频道",
            )],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/other.m3u8", "组一")],
        );
        let measured_at = fixture.now - 3;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("指纹");
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let channels: Vec<_> = fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .filter(|channel| channel.source_key == "k1")
            .cloned()
            .collect();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].id, "existing");
        assert!(fixture.result("sync:s1:k1").is_none());
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, PendingState::AwaitingRetry);
        assert_eq!(pending[0].attempts, 1);
        assert_eq!(pending[0].next_due, fixture.now + 60);
        assert_eq!(
            fixture
                .ledger("s1", "inc", &fingerprint)
                .expect("账本")
                .status,
            LedgerStatus::Measured
        );
    }

    #[tokio::test]
    async fn parent_commit_drops_invalid_children_and_recomputes_guard() {
        let mut config = config_with_sources(&["s1", "s2"]);
        config.quality.max_remove_ratio = 0.75;
        config.quality.min_remove_count = 1;
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel(
                "s1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "旧名",
            )],
        ));
        let fixture = Fixture::new(config);
        let state1 = fixture.seed_state("s1", "inc", 1);
        let state2 = fixture.seed_state("s2", "inc", 1);
        let rows1 = fixture.seed_pending(
            "s1",
            &[pending_url_change(
                &state1,
                "g1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "newkey",
                "http://up/new.m3u8",
                "新组",
            )],
        );
        let rows2 = fixture.seed_pending(
            "s2",
            &[pending_new(&state2, "k2", "http://up/k2.m3u8", "组二")],
        );
        let measured_at = fixture.now - 2;
        let samples1 =
            fixture.prepare_samples(&state1, &rows1, &[SampleOutcome::Fail], measured_at);
        let samples2 =
            fixture.prepare_samples(&state2, &rows2, &[SampleOutcome::Pass], measured_at);
        let fp1 = samples1[0].candidate_fingerprint.clone().expect("指纹");
        let fp2 = samples2[0].candidate_fingerprint.clone().expect("指纹");
        fixture
            .update_config(|config| {
                let source = config
                    .playlist
                    .sources
                    .iter_mut()
                    .find(|source| source.id == "s2")
                    .unwrap();
                source.enabled = false;
            })
            .await;
        let mut samples_by_slot = HashMap::new();
        samples_by_slot.insert(SlotKey::Source("s1".into()), samples1);
        samples_by_slot.insert(SlotKey::Source("s2".into()), samples2);
        let (_run_id, report) = feed_parent(&fixture, RunScope::All, false, samples_by_slot).await;
        assert_eq!(report.disposition, TaskDisposition::Done);

        let snapshot = fixture.state.snapshot();
        let s1_channels: Vec<_> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .filter(|channel| channel.source_id == "s1")
            .collect();
        assert_eq!(s1_channels.len(), 1);
        assert_eq!(s1_channels[0].url, "http://up/old.m3u8");
        assert_eq!(s1_channels[0].source_key, "oldkey");
        assert!(snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_id != "s2"));

        let result = fixture.result("sync:s1:newkey").expect("s1 结果");
        assert_eq!(result.action, "removal_paused");
        assert_eq!(result.guard_scope, "all");
        assert_eq!(result.attempts, 1);
        assert_eq!(result.next_check_at, fixture.now + 60);
        assert!(
            fixture.result("sync:s2:k2").is_none(),
            "失效子样本不得写结果"
        );
        let pending1 = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 s1 pending");
        assert_eq!(pending1.len(), 1);
        assert_eq!(pending1[0].state, PendingState::Held);
        assert_eq!(pending1[0].guard_scope, GuardScope::All);
        assert_eq!(pending1[0].attempts, 1);
        assert_eq!(pending1[0].next_due, fixture.now + 60);
        assert!(
            fixture
                .state
                .task_store
                .pending_for_source("s2")
                .expect("查询 s2 pending")
                .is_empty(),
            "停用源的 pending 必须清理"
        );
        assert_eq!(
            fixture.ledger("s1", "inc", &fp1).expect("s1 账本").status,
            LedgerStatus::RemovalPaused
        );
        assert_eq!(
            fixture.ledger("s2", "inc", &fp2).expect("s2 账本").status,
            LedgerStatus::Measured
        );
        assert_eq!(fixture.state_row("s2").generation, 1);
    }

    #[tokio::test]
    async fn parent_commit_applies_multiple_sources_atomically() {
        let mut config = config_with_sources(&["s1", "s2"]);
        config.playlist.sources[0].enabled = true;
        let fixture = Fixture::new(config);
        let state1 = fixture.seed_state("s1", "inc", 1);
        let state2 = fixture.seed_state("s2", "inc", 1);
        let rows1 = fixture.seed_pending(
            "s1",
            &[pending_new(&state1, "k1", "http://up/k1.m3u8", "组一")],
        );
        let rows2 = fixture.seed_pending(
            "s2",
            &[pending_new(&state2, "k2", "http://up/k2.m3u8", "组二")],
        );
        let measured_at = fixture.now - 3;
        let samples1 =
            fixture.prepare_samples(&state1, &rows1, &[SampleOutcome::Pass], measured_at);
        let samples2 =
            fixture.prepare_samples(&state2, &rows2, &[SampleOutcome::Pass], measured_at);
        let mut samples_by_slot = HashMap::new();
        samples_by_slot.insert(SlotKey::Source("s1".into()), samples1);
        samples_by_slot.insert(SlotKey::Source("s2".into()), samples2);
        let (_run_id, report) = feed_parent(&fixture, RunScope::All, false, samples_by_slot).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let snapshot = fixture.state.snapshot();
        let keys: HashSet<&str> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .map(|channel| channel.source_key.as_str())
            .collect();
        assert!(keys.contains("k1"));
        assert!(keys.contains("k2"));
        for key in ["sync:s1:k1", "sync:s2:k2"] {
            let result = fixture.result(key).expect("结果");
            assert_eq!(result.action, "admitted");
            assert_eq!(result.source_generation, 1);
        }
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 s1 pending")
            .is_empty());
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s2")
            .expect("查询 s2 pending")
            .is_empty());

        // 一条无效载荷导致整个父事务回滚，两源均无改动。
        let fixture = Fixture::new({
            let mut config = config_with_sources(&["s1", "s2"]);
            config.playlist.sources[0].enabled = true;
            config
        });
        let state1 = fixture.seed_state("s1", "inc", 1);
        let state2 = fixture.seed_state("s2", "inc", 1);
        let rows1 = fixture.seed_pending(
            "s1",
            &[pending_new(&state1, "k1", "http://up/k1.m3u8", "组一")],
        );
        let rows2 = fixture.seed_pending(
            "s2",
            &[pending_new(&state2, "k2", "http://up/k2.m3u8", "组二")],
        );
        let samples1 =
            fixture.prepare_samples(&state1, &rows1, &[SampleOutcome::Pass], measured_at);
        let samples2 =
            fixture.prepare_samples(&state2, &rows2, &[SampleOutcome::Pass], measured_at);
        let fp2 = samples2[0].candidate_fingerprint.clone().expect("指纹");
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_pending SET payload = 'not-json' WHERE source_id = 's2'",
                    [],
                )?;
                Ok(())
            })
            .expect("破坏载荷");
        let mut samples_by_slot = HashMap::new();
        samples_by_slot.insert(SlotKey::Source("s1".into()), samples1);
        samples_by_slot.insert(SlotKey::Source("s2".into()), samples2);
        let (_run_id, report) = feed_parent(&fixture, RunScope::All, false, samples_by_slot).await;
        assert_eq!(report.disposition, TaskDisposition::Failed);
        let snapshot = fixture.state.snapshot();
        assert!(snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_key != "k1" && channel.source_key != "k2"));
        assert!(fixture.result("sync:s1:k1").is_none());
        assert!(fixture.result("sync:s2:k2").is_none());
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 s1 pending")
                .len(),
            1
        );
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("s2")
                .expect("查询 s2 pending")
                .len(),
            1
        );
        assert_eq!(
            fixture.ledger("s2", "inc", &fp2).expect("账本").status,
            LedgerStatus::Measured
        );
    }

    #[tokio::test]
    async fn manual_channel_commit_hides_on_fail_keeps_on_probe_error() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.interval_hours = 6;
        config.quality.stale_keep_secs = 60;
        config.groups.push(Group {
            id: "g1".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![
                Channel {
                    id: "c1".into(),
                    name: "频道1".into(),
                    url: "http://up/manual1.m3u8".into(),
                    ..Channel::default()
                },
                Channel {
                    id: "c2".into(),
                    name: "频道2".into(),
                    url: "http://up/manual2.m3u8".into(),
                    ..Channel::default()
                },
            ],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        fixture.put_result(&QualityResult {
            key: "channel:g1/c1".into(),
            scope: "manual".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            action: "kept".into(),
            ok: false,
            reason: "unreachable".into(),
            url_hash: url_hash_hex("http://up/manual1.m3u8"),
            first_fail_at: Some(fixture.now - 61),
            checked_at: fixture.now - 70,
            measured_at: fixture.now - 70,
            ..QualityResult::default()
        });
        let task = Task::admission_sync(
            SlotKey::ManualChannel {
                gid: "g1".into(),
                cid: "c1".into(),
            },
            "",
            "",
            0,
            None,
            false,
            fixture.now,
        );
        let measured_at = fixture.now - 3;
        let sample = manual_sample(
            "g1",
            "c1",
            "http://up/manual1.m3u8",
            SampleOutcome::Fail,
            measured_at,
        );
        let report = commit_single(
            &fixture.state,
            &task,
            &[sample],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("channel:g1/c1").expect("手动频道结果");
        assert_eq!(result.action, "hidden");
        assert_eq!(result.scope, "manual");
        assert_eq!(result.source_generation, 0);
        assert_eq!(result.guard_scope, "source");
        assert_eq!(result.measured_at, measured_at);
        assert!(!result.ok);
        assert_eq!(result.reason, "unreachable");
        assert_eq!(result.attempts, 1);
        let entry = fixture.state.quality.get("g1", "c1").expect("质量状态条目");
        assert!(!entry.ok());
        assert_eq!(entry.first_fail_at, Some(fixture.now - 61));
        let ledger_count: i64 = {
            let conn = fixture
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            conn.query_row("SELECT COUNT(*) FROM quality_ledger", [], |row| row.get(0))
                .expect("账本计数")
        };
        assert_eq!(ledger_count, 0, "手动频道不写账本");
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());

        let sample = manual_sample(
            "g1",
            "c2",
            "http://up/manual2.m3u8",
            SampleOutcome::ProbeError,
            fixture.now - 2,
        );
        let report = commit_single(
            &fixture.state,
            &task,
            &[sample],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("channel:g1/c2").expect("探测错误结果");
        assert_eq!(result.action, "kept");
        assert_eq!(result.reason, "probe_error");
        assert_eq!(result.first_fail_at, None);
        assert!(
            fixture.state.quality.get("g1", "c2").is_none(),
            "探测错误不改手动频道质量状态"
        );
    }

    #[tokio::test]
    async fn manual_probe_error_preserves_hidden_result_and_memory() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.interval_hours = 6;
        config.quality.stale_keep_secs = 0;
        config.groups.push(Group {
            id: "g1".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "c1".into(),
                name: "频道1".into(),
                url: "http://up/manual1.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let task = Task::admission_sync(
            SlotKey::ManualChannel {
                gid: "g1".into(),
                cid: "c1".into(),
            },
            "",
            "",
            0,
            None,
            false,
            fixture.now,
        );
        let fail = manual_sample(
            "g1",
            "c1",
            "http://up/manual1.m3u8",
            SampleOutcome::Fail,
            fixture.now - 4,
        );
        let report = commit_single(
            &fixture.state,
            &task,
            &[fail],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let hidden = fixture.result("channel:g1/c1").expect("隐藏结果");
        assert_eq!(hidden.action, "hidden");
        let first_fail_at = hidden.first_fail_at;
        assert!(first_fail_at.is_some());
        assert!(fixture.state.quality.get("g1", "c1").is_some());

        let error = manual_sample(
            "g1",
            "c1",
            "http://up/manual1.m3u8",
            SampleOutcome::ProbeError,
            fixture.now - 2,
        );
        let report = commit_single(
            &fixture.state,
            &task,
            &[error],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("channel:g1/c1").expect("探测错误结果");
        assert_eq!(result.action, "hidden");
        assert_eq!(result.reason, "unreachable");
        assert_eq!(result.first_fail_at, first_fail_at);
        assert_eq!(result.attempts, 2);
        let entry = fixture.state.quality.get("g1", "c1").expect("质量状态条目");
        assert!(!entry.ok());
        assert_eq!(entry.first_fail_at, first_fail_at);
    }

    #[tokio::test]
    async fn measure_only_skips_sync_results_and_config() {
        let mut config = base_config();
        config.quality.enabled = false;
        config.groups.push(Group {
            id: "g1".into(),
            name: "手动组".into(),
            channels: vec![Channel {
                id: "c1".into(),
                name: "频道1".into(),
                url: "http://up/manual1.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let measured_at = fixture.now - 4;
        let sync_samples =
            fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let sync_fp = sync_samples[0].candidate_fingerprint.clone().expect("指纹");
        let manual = manual_sample(
            "g1",
            "c1",
            "http://up/manual1.m3u8",
            SampleOutcome::Pass,
            measured_at,
        );
        let mut samples = sync_samples;
        samples.push(manual);
        let task = admission_task(&fixture, "s1", "inc", 1);
        let config_before = serde_json::to_value(fixture.state.snapshot().as_ref()).expect("配置");
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(
            fixture.result("sync:s1:k1").is_none(),
            "仅测量不得写同步结果"
        );
        let config_after = serde_json::to_value(fixture.state.snapshot().as_ref()).expect("配置");
        assert_eq!(config_before, config_after, "仅测量不得改配置");
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, PendingState::AwaitingProbe);
        assert_eq!(pending[0].attempts, 0);
        assert_eq!(pending[0].next_due, 0);
        let ledger = fixture.ledger("s1", "inc", &sync_fp).expect("测量行");
        assert_eq!(ledger.status, LedgerStatus::Measured);
        assert_eq!(ledger.next_check_at, 0);
        let manual_result = fixture.result("channel:g1/c1").expect("手动频道结果");
        assert_eq!(manual_result.action, "kept");
        assert_eq!(manual_result.scope, "manual");
        assert_eq!(manual_result.source_generation, 0);
        assert_eq!(manual_result.measured_at, measured_at);
        assert_eq!(manual_result.next_check_at, measured_at + 6 * 3_600);
        assert_eq!(manual_result.attempts, 0);
        assert!(!manual_result.cached);
        assert!(
            fixture.state.quality.get("g1", "c1").is_none(),
            "仅测量不写手动频道内存状态"
        );
    }

    #[tokio::test]
    async fn manual_sample_with_stale_url_hash_is_dropped() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.groups.push(Group {
            id: "g1".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "c1".into(),
                name: "频道1".into(),
                url: "http://up/manual1.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let task = Task::admission_sync(
            SlotKey::ManualChannel {
                gid: "g1".into(),
                cid: "c1".into(),
            },
            "",
            "",
            0,
            None,
            false,
            fixture.now,
        );
        let mut sample = manual_sample(
            "g1",
            "c1",
            "http://up/manual1.m3u8",
            SampleOutcome::Fail,
            fixture.now - 3,
        );
        sample.url_hash = url_hash_hex("http://up/old.m3u8");
        let report = commit_single(
            &fixture.state,
            &task,
            &[sample],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture.result("channel:g1/c1").is_none());
        assert!(fixture.state.quality.get("g1", "c1").is_none());
    }

    #[tokio::test]
    async fn manual_sample_with_stale_upstream_fingerprint_is_dropped() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.groups.push(Group {
            id: "g1".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "c1".into(),
                name: "频道1".into(),
                url: "http://up/manual1.m3u8".into(),
                headers: vec![serde_json::json!({ "name": "X-Test", "value": "1" })],
                ..Channel::default()
            }],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let task = Task::admission_sync(
            SlotKey::ManualChannel {
                gid: "g1".into(),
                cid: "c1".into(),
            },
            "",
            "",
            0,
            None,
            false,
            fixture.now,
        );
        let mut sample = manual_sample(
            "g1",
            "c1",
            "http://up/manual1.m3u8",
            SampleOutcome::Fail,
            fixture.now - 3,
        );
        sample.upstream_fingerprint = "stale".into();
        let report = commit_single(
            &fixture.state,
            &task,
            &[sample],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture.result("channel:g1/c1").is_none());
        assert!(fixture.state.quality.get("g1", "c1").is_none());
    }

    struct PassProber;

    #[async_trait::async_trait]
    impl crate::quality::worker::Prober for PassProber {
        async fn probe(
            &self,
            _state: &Arc<AppState>,
            request: crate::quality::worker::ProbeRequest,
        ) -> crate::quality::gate::CandidateOutcome {
            crate::quality::gate::CandidateOutcome {
                candidate: request.candidate,
                measurement: crate::quality::rules::Measurement {
                    reachable: true,
                    probe_error: false,
                    http_status: Some(200),
                    delay_ms: Some(10),
                    speed_mib: Some(5.0),
                    width: None,
                    height: None,
                    error: None,
                },
                verdict: Verdict {
                    ok: true,
                    reachable: true,
                    reason: Reason::Pass,
                },
                bytes: 512,
                duration_ms: 1,
                ffprobe_skipped: false,
            }
        }
    }

    #[tokio::test]
    async fn execute_task_admission_probes_commits_and_detect_stub_is_empty() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let _rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let prober: Arc<dyn crate::quality::worker::Prober> = Arc::new(PassProber);
        fixture.state.prober.store(Arc::new(prober));
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = crate::quality::worker::execute_task(
            &fixture.state,
            crate::quality::queue::DispatchedTask { task: task.clone() },
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(report.stats.real_probes, 1);
        assert_eq!(report.stats.admitted, 1);
        assert_eq!(report.stats.bytes, 512, "真实探测字节进入任务统计");
        let channel = fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.source_key == "k1")
            .cloned()
            .expect("频道已加入");
        assert_eq!(channel.url, "http://up/k1.m3u8");
        let result = fixture.result("sync:s1:k1").expect("结果");
        assert_eq!(result.action, "admitted");
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert!(pending.is_empty());

        let detect = Task::detect(
            SlotKey::Source("s1".into()),
            RunScope::Source("s1".into()),
            "run-detect",
            "parent-detect",
            "",
            0,
            crate::quality::queue::TaskTrigger::Periodic,
        );
        let report = crate::quality::worker::execute_task(
            &fixture.state,
            crate::quality::queue::DispatchedTask { task: detect },
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(report.samples.is_empty());
        let mut stats = report.stats;
        stats.duration_ms = 0;
        assert_eq!(stats, TaskStats::default());
    }

    #[tokio::test]
    async fn execute_task_admission_marks_resync_due_on_needs_resync() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let _rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let task = Task::admission_sync(
            SlotKey::Source("s1".into()),
            "s1",
            "inc",
            1,
            Some("#EXTM3U\n".into()),
            false,
            fixture.now,
        );
        let report = crate::quality::worker::execute_task(
            &fixture.state,
            crate::quality::queue::DispatchedTask { task },
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Failed);
        let state_after = fixture.state_row("s1");
        assert_eq!(
            state_after.resync_due,
            report
                .note
                .as_ref()
                .map_or(fixture.now, |_| state_after.resync_due)
        );
        assert!(state_after.resync_due >= fixture.now);
    }

    fn pass_outcome(candidate: Candidate) -> crate::quality::gate::CandidateOutcome {
        crate::quality::gate::CandidateOutcome {
            candidate,
            measurement: crate::quality::rules::Measurement {
                reachable: true,
                probe_error: false,
                http_status: Some(200),
                delay_ms: Some(10),
                speed_mib: Some(5.0),
                width: None,
                height: None,
                error: None,
            },
            verdict: Verdict {
                ok: true,
                reachable: true,
                reason: Reason::Pass,
            },
            bytes: 512,
            duration_ms: 1,
            ffprobe_skipped: false,
        }
    }

    struct YieldingProber {
        flag: CancelFlag,
    }

    #[async_trait::async_trait]
    impl crate::quality::worker::Prober for YieldingProber {
        async fn probe(
            &self,
            _state: &Arc<AppState>,
            request: crate::quality::worker::ProbeRequest,
        ) -> crate::quality::gate::CandidateOutcome {
            self.flag.cancel();
            pass_outcome(request.candidate)
        }
    }

    #[tokio::test]
    async fn materialized_pass_and_fail_update_results_and_membership() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![
                sync_channel("s1", "c1", "k1", "http://up/1.m3u8", "频道1"),
                sync_channel("s1", "c2", "k2", "http://up/2.m3u8", "频道2"),
            ],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let measured_at = fixture.now - 4;
        let (pass_sample, pass_fp) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        let (fail_sample, fail_fp) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c2",
            SampleOutcome::Fail,
            measured_at,
            true,
        );
        let mut map = HashMap::new();
        map.insert(SlotKey::Source("s1".into()), vec![pass_sample, fail_sample]);
        let (_run_id, report) =
            feed_parent(&fixture, RunScope::Source("s1".into()), false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);

        let snapshot = fixture.state.snapshot();
        let keys: Vec<&str> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .map(|channel| channel.source_key.as_str())
            .collect();
        assert_eq!(keys, vec!["k1"]);
        let pass_result = fixture.result("sync:s1:k1").expect("通过结果");
        assert_eq!(pass_result.action, "admitted");
        assert_eq!(pass_result.attempts, 0);
        assert_eq!(pass_result.next_check_at, measured_at + 6 * 3_600);
        let fail_result = fixture.result("sync:s1:k2").expect("失败结果");
        assert_eq!(fail_result.action, "removed");
        assert_eq!(fail_result.attempts, 1);
        assert_eq!(fail_result.next_check_at, fixture.now + 60);
        let pass_ledger = fixture.ledger("s1", "inc", &pass_fp).expect("通过账本");
        assert_eq!(pass_ledger.status, LedgerStatus::Admitted);
        let fail_ledger = fixture.ledger("s1", "inc", &fail_fp).expect("失败账本");
        assert_eq!(fail_ledger.status, LedgerStatus::Removed);
        assert_eq!(fail_ledger.attempts, 1);
    }

    #[tokio::test]
    async fn materialized_probe_error_skips_without_removal() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel("s1", "c1", "k1", "http://up/1.m3u8", "频道1")],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let measured_at = fixture.now - 4;
        let (sample, fp) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::ProbeError,
            measured_at,
            true,
        );
        let mut map = HashMap::new();
        map.insert(SlotKey::Source("s1".into()), vec![sample]);
        let (_run_id, report) =
            feed_parent(&fixture, RunScope::Source("s1".into()), false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_key == "k1"));
        let result = fixture.result("sync:s1:k1").expect("探测错误结果");
        assert_eq!(result.action, "skipped");
        assert_eq!(result.reason, "probe_error");
        assert_eq!(result.attempts, 1);
        assert_eq!(result.next_check_at, fixture.now + 60);
        let ledger = fixture.ledger("s1", "inc", &fp).expect("账本");
        assert_eq!(ledger.status, LedgerStatus::Skipped);
        assert_eq!(ledger.attempts, 1);
    }

    #[tokio::test]
    async fn materialized_guard_trips_holds_removal_without_changes() {
        let mut config = base_config();
        config.quality.min_remove_count = 1;
        config.quality.max_remove_ratio = 0.5;
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel("s1", "c1", "k1", "http://up/1.m3u8", "频道1")],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let measured_at = fixture.now - 4;
        let (sample, fp) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::Fail,
            measured_at,
            true,
        );
        let mut map = HashMap::new();
        map.insert(SlotKey::Source("s1".into()), vec![sample]);
        let (_run_id, report) =
            feed_parent(&fixture, RunScope::Source("s1".into()), false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_key == "k1"));
        let result = fixture.result("sync:s1:k1").expect("guard 结果");
        assert_eq!(result.action, "removal_paused");
        assert_eq!(result.guard_scope, "source");
        assert_eq!(result.attempts, 1);
        assert_eq!(result.next_check_at, fixture.now + 60);
        let ledger = fixture.ledger("s1", "inc", &fp).expect("账本");
        assert_eq!(ledger.status, LedgerStatus::RemovalPaused);
        assert_eq!(ledger.attempts, 1);
    }

    #[tokio::test]
    async fn materialized_sync_follow_false_is_dropped_and_clears_pending() {
        let mut config = base_config();
        config.quality.min_remove_count = 1;
        config.quality.max_remove_ratio = 0.5;
        let mut fixed = sync_channel("s1", "c1", "k1", "http://up/1.m3u8", "固定频道");
        fixed.sync_follow = false;
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![
                fixed,
                sync_channel("s1", "c2", "k2", "http://up/2.m3u8", "普通频道"),
            ],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let _rows = fixture.seed_pending(
            "s1",
            &[pending_url_change(
                &state,
                "g1",
                "c1",
                "k1",
                "http://up/1.m3u8",
                "newkey",
                "http://up/new.m3u8",
                "新组",
            )],
        );
        let measured_at = fixture.now - 4;
        let (fixed_sample, fixed_fp) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::Fail,
            measured_at,
            true,
        );
        let (normal_sample, _normal_fp) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c2",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        let mut map = HashMap::new();
        map.insert(
            SlotKey::Source("s1".into()),
            vec![fixed_sample, normal_sample],
        );
        let (_run_id, report) =
            feed_parent(&fixture, RunScope::Source("s1".into()), false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(
            fixture.result("sync:s1:k1").is_none(),
            "固定频道样本必须丢弃"
        );
        assert_eq!(
            fixture.result("sync:s1:k2").expect("普通频道结果").action,
            "admitted",
            "固定频道不得计入 guard"
        );
        assert_eq!(
            fixture.ledger("s1", "inc", &fixed_fp).expect("账本").status,
            LedgerStatus::Measured
        );
        assert!(
            fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending")
                .is_empty(),
            "匹配的 pending 必须清理"
        );
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_key == "k1"));
        assert!(report.samples[0].invalid);
        assert_eq!(
            report.samples[0].note.as_deref(),
            Some("sync_follow_disabled")
        );
    }

    #[tokio::test]
    async fn materialized_revalidation_rejects_url_header_and_proxy_changes() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![
                sync_channel("s1", "c1", "k1", "http://up/1.m3u8", "频道1"),
                sync_channel("s1", "c2", "k2", "http://up/2.m3u8", "频道2"),
                sync_channel("s1", "c3", "k3", "http://up/3.m3u8", "频道3"),
            ],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let measured_at = fixture.now - 4;
        let (s1, fp1) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        let (s2, fp2) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c2",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        let (s3, fp3) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c3",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        fixture
            .update_config(|config| {
                let group = &mut config.groups[0];
                group.channels[0].url = "http://up/changed.m3u8".into();
                group.channels[1].headers = vec![json!({"name": "X-Test", "value": "1"})];
                group.channels[2].proxy = Some(ProxyCfg {
                    kind: "http".into(),
                    addr: "127.0.0.1:8080".into(),
                    user: None,
                    pass: None,
                });
            })
            .await;
        let mut map = HashMap::new();
        map.insert(SlotKey::Source("s1".into()), vec![s1, s2, s3]);
        let (_run_id, report) =
            feed_parent(&fixture, RunScope::Source("s1".into()), false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        for sample in &report.samples {
            assert!(sample.invalid);
            assert_eq!(sample.note.as_deref(), Some("fingerprint_mismatch"));
        }
        for key in ["sync:s1:k1", "sync:s1:k2", "sync:s1:k3"] {
            assert!(fixture.result(key).is_none(), "指纹不一致不得写结果");
        }
        for fp in [&fp1, &fp2, &fp3] {
            assert_eq!(
                fixture.ledger("s1", "inc", fp).expect("账本").status,
                LedgerStatus::Measured,
                "指纹不一致不得写 verdict"
            );
        }
        let snapshot = fixture.state.snapshot();
        assert_eq!(
            snapshot
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn materialized_revalidation_requires_fingerprint_and_matching_ledger() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![
                sync_channel("s1", "c1", "k1", "http://up/1.m3u8", "频道1"),
                sync_channel("s1", "c2", "k2", "http://up/2.m3u8", "频道2"),
                sync_channel("s1", "c3", "k3", "http://up/3.m3u8", "频道3"),
            ],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let measured_at = fixture.now - 4;
        let (mut s1, fp1) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        s1.candidate_fingerprint = None;
        let (s2, _fp2) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c2",
            SampleOutcome::Pass,
            measured_at,
            false,
        );
        let (mut s3, _fp3) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c3",
            SampleOutcome::Pass,
            measured_at,
            true,
        );
        s3.candidate_fingerprint = Some("other-fingerprint".into());
        let mut map = HashMap::new();
        map.insert(SlotKey::Source("s1".into()), vec![s1, s2, s3]);
        let (_run_id, report) =
            feed_parent(&fixture, RunScope::Source("s1".into()), false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(
            report.samples[0].note.as_deref(),
            Some("fingerprint_missing")
        );
        assert_eq!(report.samples[1].note.as_deref(), Some("ledger_missing"));
        assert_eq!(
            report.samples[2].note.as_deref(),
            Some("fingerprint_mismatch")
        );
        for key in ["sync:s1:k1", "sync:s1:k2", "sync:s1:k3"] {
            assert!(fixture.result(key).is_none());
        }
        assert!(fixture.ledger("s1", "inc", &fp1).is_some());
        assert_eq!(
            fixture.ledger("s1", "inc", &fp1).expect("账本").status,
            LedgerStatus::Measured
        );
        let ledger_count: i64 = {
            let conn = fixture
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            conn.query_row("SELECT COUNT(*) FROM quality_ledger", [], |row| row.get(0))
                .expect("账本计数")
        };
        assert_eq!(
            ledger_count, 2,
            "缺失账本不得补写 verdict，已有测量行保持原状态"
        );
    }

    #[tokio::test]
    async fn parent_paused_source_failures_do_not_trip_guard_for_healthy_sources() {
        let mut config = config_with_sources(&["s1", "s2"]);
        config.quality.min_remove_count = 1;
        config.quality.max_remove_ratio = 0.5;
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![
                sync_channel("s1", "c1", "k1", "http://up/old1.m3u8", "频道1"),
                sync_channel("s1", "c2", "k2", "http://up/old2.m3u8", "频道2"),
            ],
        ));
        let fixture = Fixture::new(config);
        let state1 = fixture.seed_state("s1", "inc", 1);
        let state2 = fixture.seed_state("s2", "inc", 1);
        let rows1 = fixture.seed_pending(
            "s1",
            &[
                pending_url_change(
                    &state1,
                    "g1",
                    "c1",
                    "k1",
                    "http://up/old1.m3u8",
                    "newA",
                    "http://up/newA.m3u8",
                    "新组",
                ),
                pending_url_change(
                    &state1,
                    "g1",
                    "c2",
                    "k2",
                    "http://up/old2.m3u8",
                    "newB",
                    "http://up/newB.m3u8",
                    "新组",
                ),
            ],
        );
        let rows2 = fixture.seed_pending(
            "s2",
            &[pending_new(&state2, "k9", "http://up/k9.m3u8", "组九")],
        );
        let measured_at = fixture.now - 3;
        let samples1 = fixture.prepare_samples(
            &state1,
            &rows1,
            &[SampleOutcome::ProbeError, SampleOutcome::Fail],
            measured_at,
        );
        let samples2 =
            fixture.prepare_samples(&state2, &rows2, &[SampleOutcome::Pass], measured_at);
        let mut map = HashMap::new();
        map.insert(SlotKey::Source("s1".into()), samples1);
        map.insert(SlotKey::Source("s2".into()), samples2);
        let (_run_id, report) = feed_parent(&fixture, RunScope::All, false, map).await;
        assert_eq!(report.disposition, TaskDisposition::Done);

        let snapshot = fixture.state.snapshot();
        let s1_keys: HashSet<&str> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .filter(|channel| channel.source_id == "s1")
            .map(|channel| channel.source_key.as_str())
            .collect();
        assert_eq!(s1_keys, HashSet::from(["k1", "k2"]));
        let s1_c1 = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.id == "c1")
            .expect("暂停源频道保留");
        assert_eq!(s1_c1.url, "http://up/old1.m3u8");
        assert!(snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_key == "k9"));
        assert_eq!(
            fixture.result("sync:s2:k9").expect("健康源结果").action,
            "admitted"
        );
        assert_eq!(
            fixture.result("sync:s1:newA").expect("探测错误结果").action,
            "skipped"
        );
        assert_eq!(
            fixture
                .result("sync:s1:newB")
                .expect("暂停源失败结果")
                .action,
            "removal_paused"
        );
        let pending1 = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 s1 pending");
        assert_eq!(pending1.len(), 2);
        for row in &pending1 {
            assert_eq!(row.state, PendingState::AwaitingRetry);
            assert_eq!(row.attempts, 1);
            assert_eq!(row.next_due, fixture.now + 60);
        }
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s2")
            .expect("查询 s2 pending")
            .is_empty());
    }

    #[tokio::test]
    async fn non_done_child_samples_are_not_committed() {
        let fixture = Fixture::new(config_with_sources(&["s1", "s2", "s3"]));
        let state1 = fixture.seed_state("s1", "inc", 1);
        let state2 = fixture.seed_state("s2", "inc", 1);
        let state3 = fixture.seed_state("s3", "inc", 1);
        let rows1 = fixture.seed_pending(
            "s1",
            &[pending_new(&state1, "k1", "http://up/k1.m3u8", "组一")],
        );
        let rows2 = fixture.seed_pending(
            "s2",
            &[pending_new(&state2, "k2", "http://up/k2.m3u8", "组二")],
        );
        let rows3 = fixture.seed_pending(
            "s3",
            &[pending_new(&state3, "k3", "http://up/k3.m3u8", "组三")],
        );
        let measured_at = fixture.now - 3;
        let samples1 =
            fixture.prepare_samples(&state1, &rows1, &[SampleOutcome::Pass], measured_at);
        let samples2 =
            fixture.prepare_samples(&state2, &rows2, &[SampleOutcome::Pass], measured_at);
        let samples3 =
            fixture.prepare_samples(&state3, &rows3, &[SampleOutcome::Pass], measured_at);
        let run_id = register_done_parent(
            &fixture,
            RunScope::All,
            false,
            &[
                (
                    SlotKey::Source("s1".into()),
                    TaskDisposition::Done,
                    samples1,
                ),
                (
                    SlotKey::Source("s2".into()),
                    TaskDisposition::Superseded,
                    samples2,
                ),
                (
                    SlotKey::Source("s3".into()),
                    TaskDisposition::Failed,
                    samples3,
                ),
            ],
        );
        assert_eq!(
            fixture
                .state
                .quality_queue
                .parent_done_samples(&run_id)
                .expect("父样本")
                .len(),
            1,
            "只有 Done 子任务样本参与父提交"
        );
        let report = commit_parent(&fixture.state, &run_id, fixture.now).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let snapshot = fixture.state.snapshot();
        let keys: HashSet<&str> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .map(|channel| channel.source_key.as_str())
            .collect();
        assert_eq!(keys, HashSet::from(["k1"]));
        assert!(fixture.result("sync:s1:k1").is_some());
        assert!(fixture.result("sync:s2:k2").is_none());
        assert!(fixture.result("sync:s3:k3").is_none());
    }

    #[tokio::test]
    async fn commit_parent_aborts_when_source_generation_changes_during_detect() {
        let fixture = Fixture::new(config_with_sources(&["s1", "s2"]));
        let state1 = fixture.seed_state("s1", "inc", 1);
        let state2 = fixture.seed_state("s2", "inc", 1);
        let rows1 = fixture.seed_pending(
            "s1",
            &[pending_new(&state1, "k1", "http://up/k1.m3u8", "组一")],
        );
        let rows2 = fixture.seed_pending(
            "s2",
            &[pending_new(&state2, "k2", "http://up/k2.m3u8", "组二")],
        );
        let measured_at = fixture.now - 3;
        let samples1 =
            fixture.prepare_samples(&state1, &rows1, &[SampleOutcome::Pass], measured_at);
        let samples2 =
            fixture.prepare_samples(&state2, &rows2, &[SampleOutcome::Pass], measured_at);
        let run_id = register_done_parent(
            &fixture,
            RunScope::All,
            false,
            &[
                (
                    SlotKey::Source("s1".into()),
                    TaskDisposition::Done,
                    samples1,
                ),
                (
                    SlotKey::Source("s2".into()),
                    TaskDisposition::Done,
                    samples2,
                ),
            ],
        );
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_source_state SET generation = 2 WHERE source_id = 's2'",
                    [],
                )?;
                Ok(())
            })
            .expect("模拟检测期间源升级");

        let outcome = commit_parent_outcome(&fixture.state, &run_id, fixture.now).await;
        assert_eq!(outcome.report.disposition, TaskDisposition::Yielded);
        assert_eq!(outcome.stale_sources, vec!["s2".to_string()]);
        assert!(fixture.result("sync:s1:k1").is_none(), "好源也不得先写入");
        assert!(fixture.result("sync:s2:k2").is_none());
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 s1 pending")
                .len(),
            1
        );
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("s2")
                .expect("查询 s2 pending")
                .len(),
            1
        );
        assert_eq!(
            fixture
                .state
                .quality_queue
                .parent_snapshot(&run_id, fixture.now)
                .expect("父运行")
                .state,
            ParentState::Active
        );
    }

    #[tokio::test]
    async fn stale_source_retry_is_capped_then_good_source_commits() {
        let fixture = Fixture::new(config_with_sources(&["s1", "s2"]));
        let state1 = fixture.seed_state("s1", "inc", 1);
        let state2 = fixture.seed_state("s2", "inc", 1);
        let rows1 = fixture.seed_pending(
            "s1",
            &[pending_new(&state1, "k1", "http://up/k1.m3u8", "组一")],
        );
        let rows2 = fixture.seed_pending(
            "s2",
            &[pending_new(&state2, "k2", "http://up/k2.m3u8", "组二")],
        );
        let measured_at = fixture.now - 3;
        let samples1 =
            fixture.prepare_samples(&state1, &rows1, &[SampleOutcome::Pass], measured_at);
        let samples2 =
            fixture.prepare_samples(&state2, &rows2, &[SampleOutcome::Pass], measured_at);
        let run_id = register_done_parent(
            &fixture,
            RunScope::All,
            false,
            &[
                (
                    SlotKey::Source("s1".into()),
                    TaskDisposition::Done,
                    samples1.clone(),
                ),
                (
                    SlotKey::Source("s2".into()),
                    TaskDisposition::Done,
                    samples2.clone(),
                ),
            ],
        );
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_source_state SET generation = 2 WHERE source_id = 's2'",
                    [],
                )?;
                Ok(())
            })
            .expect("模拟检测期间源升级");
        let queue = &fixture.state.quality_queue;
        let config = fixture.state.snapshot();
        let budget_before = queue.parent_budget(&run_id, &config).expect("单轮预算");
        for attempt in 0..crate::quality::queue::MAX_STALE_RETRIES {
            let outcome = commit_parent_outcome(&fixture.state, &run_id, fixture.now).await;
            assert_eq!(outcome.report.disposition, TaskDisposition::Yielded);
            assert_eq!(outcome.stale_sources, vec!["s2".to_string()]);
            assert!(
                queue.retry_stale_children(&run_id, &outcome.stale_sources, fixture.now),
                "第 {} 次应重置 s2",
                attempt + 1
            );
            let dispatched = queue.try_dispatch(fixture.now).expect("重跑 s2 检测");
            assert_eq!(dispatched.task.slot, SlotKey::Source("s2".into()));
            let report = TaskReport {
                task_id: dispatched.task.task_id.clone(),
                generation: dispatched.task.generation,
                disposition: TaskDisposition::Done,
                stats: TaskStats::default(),
                samples: samples2.clone(),
                note: None,
            };
            let finished = queue.finish(
                &dispatched.task.task_id,
                dispatched.task.generation,
                report,
                fixture.now,
            );
            assert_eq!(finished.parent_ready.as_deref(), Some(run_id.as_str()));
        }
        let budget_after = queue.parent_budget(&run_id, &config).expect("单轮预算");
        assert!(
            Arc::ptr_eq(&budget_before, &budget_after),
            "重跑不得重置单轮预算"
        );
        let snapshot = queue.parent_snapshot(&run_id, fixture.now).expect("父运行");
        let child2 = snapshot
            .children
            .iter()
            .find(|child| child.slot == SlotKey::Source("s2".into()))
            .expect("s2 子任务");
        assert_eq!(child2.retries, crate::quality::queue::MAX_STALE_RETRIES);

        let outcome = commit_parent_outcome(&fixture.state, &run_id, fixture.now).await;
        assert_eq!(outcome.report.disposition, TaskDisposition::Done);
        assert!(outcome.stale_sources.is_empty());
        let note = outcome.report.note.as_deref().unwrap_or_default();
        assert!(note.contains("s2"), "放弃的源必须写入报告提示: {note}");
        assert!(fixture.result("sync:s1:k1").is_some());
        assert!(fixture.result("sync:s2:k2").is_none());
        assert!(
            fixture
                .state
                .task_store
                .pending_for_source("s2")
                .expect("查询 s2 pending")
                .len()
                == 1
        );
    }

    #[tokio::test]
    async fn commit_parent_cancelled_while_waiting_for_lock_writes_nothing() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let measured_at = fixture.now - 3;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        let fingerprint = samples[0].candidate_fingerprint.clone().expect("指纹");
        let run_id = register_done_parent(
            &fixture,
            RunScope::All,
            false,
            &[(SlotKey::Source("s1".into()), TaskDisposition::Done, samples)],
        );
        let guard = fixture.state.admission_lock.clone().lock_owned().await;
        let state_clone = fixture.state.clone();
        let run_clone = run_id.clone();
        let now = fixture.now;
        let handle =
            tokio::spawn(async move { commit_parent(&state_clone, &run_clone, now).await });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            fixture
                .state
                .quality_queue
                .cancel_parent(Some(&run_id), fixture.now)
                .is_some(),
            "取消必须生效"
        );
        drop(guard);
        let report = handle.await.expect("提交任务结束");
        assert_ne!(report.disposition, TaskDisposition::Done);
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_key != "k1"));
        assert!(fixture.result("sync:s1:k1").is_none());
        assert_eq!(
            fixture
                .ledger("s1", "inc", &fingerprint)
                .expect("账本")
                .status,
            LedgerStatus::Measured
        );
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn paused_periodic_parent_commits_and_finish_keeps_manual_active() {
        let fixture = Fixture::new(config_with_sources(&["s1", "s2"]));
        let state1 = fixture.seed_state("s1", "inc", 1);
        let state2 = fixture.seed_state("s2", "inc", 1);
        let rows1 = fixture.seed_pending(
            "s1",
            &[pending_new(&state1, "k1", "http://up/k1.m3u8", "组一")],
        );
        let rows2 = fixture.seed_pending(
            "s2",
            &[pending_new(&state2, "k2", "http://up/k2.m3u8", "组二")],
        );
        let measured_at = fixture.now - 3;
        let samples1 =
            fixture.prepare_samples(&state1, &rows1, &[SampleOutcome::Pass], measured_at);
        let samples2 =
            fixture.prepare_samples(&state2, &rows2, &[SampleOutcome::Pass], measured_at);
        let periodic_id = register_done_parent(
            &fixture,
            RunScope::All,
            false,
            &[(
                SlotKey::Source("s1".into()),
                TaskDisposition::Done,
                samples1,
            )],
        );
        let queue = &fixture.state.quality_queue;
        let manual_id = format!("manual-{}", uuid::Uuid::new_v4());
        let manual = ParentRun {
            run_id: manual_id.clone(),
            trigger: RunTrigger::Manual,
            scope: RunScope::All,
            kind: ParentKind::Manual,
            state: ParentState::Queued,
            cancel: CancelFlag::new(),
            created_at: fixture.now,
            started_at: None,
            finished_at: None,
            children: BTreeMap::new(),
            stats: TaskStats::default(),
            bypass_cache: false,
            include_not_due: false,
            measure_only: false,
        };
        queue.register_parent(manual, vec![SlotKey::Source("s2".into())], fixture.now);
        assert_eq!(
            queue
                .parent_snapshot(&periodic_id, fixture.now)
                .expect("周期父运行")
                .state,
            ParentState::Paused
        );
        assert_eq!(
            queue
                .parent_snapshot(&manual_id, fixture.now)
                .expect("手动父运行")
                .state,
            ParentState::Active
        );
        let report = commit_parent(&fixture.state, &periodic_id, fixture.now).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(queue.finish_parent(&periodic_id, ParentState::Done, report.stats, fixture.now));
        assert_eq!(
            queue
                .parent_snapshot(&periodic_id, fixture.now)
                .expect("周期父运行")
                .state,
            ParentState::Done
        );
        assert_eq!(
            queue
                .parent_snapshot(&manual_id, fixture.now)
                .expect("手动父运行")
                .state,
            ParentState::Active,
            "完成暂停的周期父运行不得干扰活动的手动父运行"
        );
        assert_eq!(
            queue.active_parent_id().as_deref(),
            Some(manual_id.as_str())
        );

        let dispatched = queue.try_dispatch(fixture.now).expect("手动子任务");
        assert_eq!(dispatched.task.slot, SlotKey::Source("s2".into()));
        let child_report = TaskReport {
            task_id: dispatched.task.task_id.clone(),
            generation: dispatched.task.generation,
            disposition: TaskDisposition::Done,
            stats: TaskStats::default(),
            samples: samples2,
            note: None,
        };
        let outcome = queue.finish(
            &dispatched.task.task_id,
            dispatched.task.generation,
            child_report,
            fixture.now,
        );
        assert_eq!(outcome.parent_ready.as_deref(), Some(manual_id.as_str()));
        let report = commit_parent(&fixture.state, &manual_id, fixture.now).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(queue.finish_parent(&manual_id, ParentState::Done, report.stats, fixture.now));
        assert_eq!(queue.active_parent_id(), None, "不得留下活动父运行");
        let snapshot = fixture.state.snapshot();
        let keys: HashSet<&str> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .map(|channel| channel.source_key.as_str())
            .collect();
        assert!(keys.contains("k1"));
        assert!(keys.contains("k2"));
    }

    #[tokio::test]
    async fn admission_task_yield_and_truncate_enqueue_retry() {
        let mut config = base_config();
        config.quality.concurrency = 1;
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let _rows = fixture.seed_pending(
            "s1",
            &[
                pending_new(&state, "k1", "http://up/k1.m3u8", "组一"),
                pending_new(&state, "k2", "http://up/k2.m3u8", "组二"),
            ],
        );
        let task = admission_task(&fixture, "s1", "inc", 1);
        let flag = task.yield_requested.clone();
        let prober: Arc<dyn crate::quality::worker::Prober> = Arc::new(YieldingProber { flag });
        fixture.state.prober.store(Arc::new(prober));
        let report =
            crate::quality::worker::execute_task(&fixture.state, DispatchedTask { task }).await;
        assert_eq!(report.disposition, TaskDisposition::Yielded);
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].planned_key, "k2");
        assert_eq!(pending[0].state, PendingState::AwaitingRetry);
        let snap = fixture.state.quality_queue.snapshot(fixture.now);
        assert!(snap.slots.iter().any(|slot| {
            slot.slot == SlotKey::Source("s1".into())
                && slot.queued_kinds.contains(&TaskKind::AdmissionRetry)
        }));

        let mut config = base_config();
        config.quality.max_channels_per_run = 1;
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let _rows = fixture.seed_pending(
            "s1",
            &[
                pending_new(&state, "k1", "http://up/k1.m3u8", "组一"),
                pending_new(&state, "k2", "http://up/k2.m3u8", "组二"),
            ],
        );
        let prober: Arc<dyn crate::quality::worker::Prober> = Arc::new(PassProber);
        fixture.state.prober.store(Arc::new(prober));
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report =
            crate::quality::worker::execute_task(&fixture.state, DispatchedTask { task }).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].planned_key, "k2");
        assert_eq!(pending[0].state, PendingState::AwaitingRetry);
        let snap = fixture.state.quality_queue.snapshot(fixture.now);
        assert!(snap.slots.iter().any(|slot| {
            slot.slot == SlotKey::Source("s1".into())
                && slot.queued_kinds.contains(&TaskKind::AdmissionRetry)
        }));
    }

    #[tokio::test]
    async fn revalidation_unsupported_payload_version_clears_pending_and_marks_resync() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_pending SET payload_version = 0, payload = 'not-json' WHERE id = ?1",
                    rusqlite::params![rows[0].id],
                )?;
                Ok(())
            })
            .expect("写旧载荷版本");
        let sample = SampleSummary {
            slot: SlotKey::Source("s1".into()),
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            pending_id: Some(rows[0].id),
            candidate_fingerprint: Some("fp".into()),
            gid: String::new(),
            cid: String::new(),
            source_key: "k1".into(),
            url_hash: String::new(),
            upstream_fingerprint: String::new(),
            identity_key: "k1".into(),
            guard_scope: GuardScope::Source,
            outcome: SampleOutcome::Pass,
            class: SampleClass::RealProbe,
            measured_at: fixture.now - 2,
            attempts: 0,
            probe_group: "probe".into(),
            measurement: None,
            invalid: false,
            note: None,
        };
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &[sample],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
        let state_after = fixture.state_row("s1");
        assert_eq!(state_after.resync_due, fixture.now);
        assert!(fixture.result("sync:s1:k1").is_none());
    }

    #[tokio::test]
    async fn commit_new_cache_reuse_pass_zeros_attempts() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let mut row = pending_new(&state, "k1", "http://up/k1.m3u8", "组一");
        row.attempts = 3;
        let rows = fixture.seed_pending("s1", &[row]);
        fixture.put_result(&QualityResult {
            key: "sync:s1:k1".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "k1".into(),
            action: "rejected".into(),
            ok: false,
            attempts: 4,
            checked_at: fixture.now - 10,
            measured_at: fixture.now - 10,
            ..QualityResult::default()
        });
        let measured_at = fixture.now - 5;
        let mut samples =
            fixture.prepare_samples(&state, &rows, &[SampleOutcome::Pass], measured_at);
        samples[0].class = SampleClass::CacheReuse;
        samples[0].measurement = Some(measurement_for(SampleOutcome::Pass));
        let task = admission_task(&fixture, "s1", "inc", 1);
        let report = commit_single(
            &fixture.state,
            &task,
            &samples,
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(report.stats.admitted, 1);
        let result = fixture.result("sync:s1:k1").expect("通过结果行");
        assert_eq!(result.action, "admitted");
        assert_eq!(result.attempts, 0, "缓存复用通过必须归零 attempts");
        assert!(result.cached);
        assert_eq!(result.measured_at, measured_at);
        assert_eq!(result.next_check_at, measured_at + 6 * 3_600);
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")
            .is_empty());
    }

    #[tokio::test]
    async fn commit_materialized_host_reuse_pass_zeros_attempts() {
        let mut config = base_config();
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel("s1", "c1", "k1", "http://up/1.m3u8", "频道1")],
        ));
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        fixture.put_result(&QualityResult {
            key: "sync:s1:k1".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "k1".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            action: "kept".into(),
            ok: false,
            attempts: 5,
            checked_at: fixture.now - 10,
            measured_at: fixture.now - 10,
            ..QualityResult::default()
        });
        let measured_at = fixture.now - 4;
        let (mut sample, _fingerprint) = materialized_sample(
            &fixture,
            &state,
            "g1",
            "c1",
            SampleOutcome::Pass,
            measured_at,
            false,
        );
        sample.class = SampleClass::HostReuse;
        sample.measurement = Some(measurement_for(SampleOutcome::Pass));
        let mut samples_by_slot = HashMap::new();
        samples_by_slot.insert(SlotKey::Source("s1".into()), vec![sample]);
        let (_run_id, report) = feed_parent(
            &fixture,
            RunScope::Source("s1".into()),
            false,
            samples_by_slot,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("sync:s1:k1").expect("通过结果行");
        assert_eq!(result.action, "admitted");
        assert_eq!(result.attempts, 0, "主机复用通过必须归零 attempts");
        assert!(result.cached);
        assert_eq!(result.measured_at, measured_at);
        assert_eq!(result.next_check_at, measured_at + 6 * 3_600);
    }

    #[tokio::test]
    async fn manual_reuse_pass_zeros_previous_attempts() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.interval_hours = 6;
        config.groups.push(Group {
            id: "g1".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "c1".into(),
                name: "频道1".into(),
                url: "http://up/manual1.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        fixture.put_result(&QualityResult {
            key: "channel:g1/c1".into(),
            scope: "manual".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            url_hash: url_hash_hex("http://up/manual1.m3u8"),
            action: "kept".into(),
            ok: false,
            attempts: 4,
            checked_at: fixture.now - 10,
            measured_at: fixture.now - 10,
            ..QualityResult::default()
        });
        let task = Task::admission_sync(
            SlotKey::ManualChannel {
                gid: "g1".into(),
                cid: "c1".into(),
            },
            "",
            "",
            0,
            None,
            false,
            fixture.now,
        );
        let measured_at = fixture.now - 3;
        let mut sample = manual_sample(
            "g1",
            "c1",
            "http://up/manual1.m3u8",
            SampleOutcome::Pass,
            measured_at,
        );
        sample.class = SampleClass::CacheReuse;
        let report = commit_single(
            &fixture.state,
            &task,
            &[sample],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("channel:g1/c1").expect("通过结果行");
        assert_eq!(result.action, "kept");
        assert_eq!(result.attempts, 0, "复用通过必须归零 attempts");
        assert!(result.cached);
        assert_eq!(result.next_check_at, measured_at + 6 * 3_600);
        assert!(fixture
            .state
            .quality
            .get("g1", "c1")
            .expect("质量状态")
            .ok());
    }

    #[tokio::test]
    async fn manual_measure_only_reuse_pass_zeros_previous_attempts() {
        let mut config = Config::default();
        config.quality.enabled = false;
        config.quality.interval_hours = 6;
        config.groups.push(Group {
            id: "g1".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "c1".into(),
                name: "频道1".into(),
                url: "http://up/manual1.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        fixture.put_result(&QualityResult {
            key: "channel:g1/c1".into(),
            scope: "manual".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            url_hash: url_hash_hex("http://up/manual1.m3u8"),
            action: "kept".into(),
            ok: false,
            attempts: 4,
            checked_at: fixture.now - 10,
            measured_at: fixture.now - 10,
            ..QualityResult::default()
        });
        let task = Task::admission_sync(
            SlotKey::ManualChannel {
                gid: "g1".into(),
                cid: "c1".into(),
            },
            "",
            "",
            0,
            None,
            false,
            fixture.now,
        );
        let measured_at = fixture.now - 2;
        let mut sample = manual_sample(
            "g1",
            "c1",
            "http://up/manual1.m3u8",
            SampleOutcome::Pass,
            measured_at,
        );
        sample.class = SampleClass::HostReuse;
        let report = commit_single(
            &fixture.state,
            &task,
            &[sample],
            StopReason::Done,
            fixture.now,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("channel:g1/c1").expect("通过结果行");
        assert_eq!(result.action, "kept");
        assert_eq!(result.attempts, 0, "仅测量复用通过必须归零 attempts");
        assert!(result.cached);
        assert_eq!(result.next_check_at, measured_at + 6 * 3_600);
    }

    #[tokio::test]
    async fn commit_parent_rejected_new_candidate_cleans_empty_target_group_and_persists() {
        let mut config = base_config();
        config.playlist.sources.push(PlaylistSource {
            id: "s2".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        let mut empty = sync_group("g-empty", "s1", "组一", Vec::new());
        empty
            .extra
            .insert("sync_target".into(), json!("group:组一"));
        let mut full = sync_group(
            "g-full",
            "s1",
            "组一",
            vec![sync_channel(
                "s1",
                "c1",
                "kept",
                "http://up/kept.m3u8",
                "保留",
            )],
        );
        full.extra.insert("sync_target".into(), json!("group:组一"));
        let manual = Group {
            id: "g-manual".into(),
            name: "手工".into(),
            origin: "manual".into(),
            ..Group::default()
        };
        let mut other = sync_group("g-other", "s2", "组一", Vec::new());
        other
            .extra
            .insert("sync_target".into(), json!("group:组一"));
        config.groups.extend([empty, full, manual, other]);
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "组一")],
        );
        let measured_at = fixture.now - 5;
        let samples = fixture.prepare_samples(&state, &rows, &[SampleOutcome::Fail], measured_at);
        let mut samples_by_slot = HashMap::new();
        samples_by_slot.insert(SlotKey::Source("s1".into()), samples);
        let (_run_id, report) = feed_parent(
            &fixture,
            RunScope::Source("s1".into()),
            false,
            samples_by_slot,
        )
        .await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture.result("sync:s1:k1").expect("结果行");
        assert_eq!(result.action, "rejected");
        assert_eq!(result.attempts, 1);
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, PendingState::AwaitingRetry);
        assert_eq!(pending[0].attempts, 1);
        let snapshot = fixture.state.snapshot();
        let ids: HashSet<&str> = snapshot
            .groups
            .iter()
            .map(|group| group.id.as_str())
            .collect();
        assert!(!ids.contains("g-empty"), "被拒候选的空目标组应移除");
        assert!(ids.contains("g-full"), "非空组保留");
        assert!(ids.contains("g-manual"), "手工组保留");
        assert!(ids.contains("g-other"), "其他源的组保留");
        let saved = fixture
            .state
            .config_store
            .load()
            .expect("读取库内配置")
            .expect("配置已持久化");
        let saved_ids: HashSet<&str> = saved.groups.iter().map(|group| group.id.as_str()).collect();
        assert_eq!(saved_ids, ids, "持久化配置应与内存一致");
        assert!(!saved_ids.contains("g-empty"));
    }

    fn orphan_result_row(action: &str, now: i64) -> QualityResult {
        QualityResult {
            key: "sync:s1:k1".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "k1".into(),
            gid: "g-old".into(),
            cid: "c-old".into(),
            name: "频道1".into(),
            target_group: "体育".into(),
            url_hash: url_hash_hex("http://up/k1.m3u8"),
            url: "http://up/k1.m3u8".into(),
            action: action.into(),
            reason: "unreachable".into(),
            ok: false,
            checked_at: now - 100,
            measured_at: now - 100,
            cached: false,
            source_generation: 1,
            attempts: 0,
            guard_scope: "source".into(),
            ..QualityResult::default()
        }
    }

    fn orphan_sample(
        fixture: &Fixture,
        state: &SourceState,
        result: &QualityResult,
        outcome: SampleOutcome,
        measured_at: i64,
    ) -> SampleSummary {
        let config = fixture.state.snapshot();
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == result.source_id)
            .expect("测试源存在");
        let (candidate, _) =
            crate::quality::schedule::orphan_sync_plan(config.as_ref(), source, result)
                .expect("重建孤儿候选");
        SampleSummary {
            slot: SlotKey::Source(result.source_id.clone()),
            source_id: candidate.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation: state.generation,
            pending_id: None,
            candidate_fingerprint: None,
            gid: candidate.gid.clone(),
            cid: candidate.cid.clone(),
            source_key: candidate.source_key.clone(),
            url_hash: candidate.url_hash.clone(),
            upstream_fingerprint: String::new(),
            identity_key: candidate.source_key.clone(),
            guard_scope: GuardScope::Source,
            outcome,
            class: SampleClass::OrphanResult,
            measured_at,
            attempts: 0,
            probe_group: format!("orphan-{}", result.key),
            measurement: Some(measurement_for(outcome)),
            invalid: false,
            note: None,
        }
    }

    #[tokio::test]
    async fn orphan_removed_result_recheck_pass_restores_channel_into_group() {
        let config = base_config();
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let previous = orphan_result_row("removed", fixture.now);
        fixture.put_result(&previous);
        let scope = RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k1".into(),
        };
        let config = fixture.state.snapshot();
        assert!(crate::quality::schedule::scope_exists_with_results(
            &config,
            &fixture.state.task_store,
            &fixture.state.quality_store,
            &scope
        ));
        assert!(crate::quality::schedule::scope_has_active_with_results(
            &config,
            &fixture.state.task_store,
            &fixture.state.quality_store,
            &scope
        ));
        let work = crate::quality::schedule::build_detect_work(
            &fixture.state,
            &config,
            &scope,
            crate::quality::queue::TaskTrigger::Manual,
            true,
            false,
            fixture.now,
        )
        .expect("构造检测工作");
        assert_eq!(work.len(), 1);
        assert_eq!(work[0].1.len(), 1);
        assert_eq!(
            work[0].1[0].class,
            crate::quality::worker::WorkItemClass::OrphanResult
        );

        let sample = orphan_sample(
            &fixture,
            &state,
            &previous,
            SampleOutcome::Pass,
            fixture.now - 10,
        );
        let mut samples_by_slot = HashMap::new();
        samples_by_slot.insert(SlotKey::Source("s1".into()), vec![sample]);
        let (_run_id, report) = feed_parent(&fixture, scope, false, samples_by_slot).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let updated = fixture.result("sync:s1:k1").expect("结果行");
        assert_eq!(updated.action, "admitted");
        assert_eq!(updated.reason, "pass");
        let snapshot = fixture.state.snapshot();
        let group = snapshot
            .groups
            .iter()
            .find(|group| group.name == "体育")
            .expect("恢复目标分组");
        let channel = group
            .channels
            .iter()
            .find(|channel| channel.source_id == "s1" && channel.source_key == "k1")
            .expect("频道恢复进分组");
        assert_eq!(channel.url, "http://up/k1.m3u8");
        assert_eq!(updated.gid, group.id);
        assert_eq!(updated.cid, channel.id);
    }

    #[tokio::test]
    async fn orphan_result_stale_after_retry_cap_is_dropped() {
        let fixture = Fixture::new(base_config());
        let state = fixture.seed_state("s1", "inc", 1);
        let previous = orphan_result_row("removed", fixture.now);
        fixture.put_result(&previous);
        let sample = orphan_sample(
            &fixture,
            &state,
            &previous,
            SampleOutcome::Pass,
            fixture.now - 10,
        );
        let run_id = register_done_parent(
            &fixture,
            RunScope::All,
            false,
            &[(
                SlotKey::Source("s1".into()),
                TaskDisposition::Done,
                vec![sample.clone()],
            )],
        );
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_source_state SET generation = 2 WHERE source_id = 's1'",
                    [],
                )?;
                Ok(())
            })
            .expect("模拟检测期间源升级");
        let queue = &fixture.state.quality_queue;
        for _ in 0..crate::quality::queue::MAX_STALE_RETRIES {
            let outcome = commit_parent_outcome(&fixture.state, &run_id, fixture.now).await;
            assert_eq!(outcome.stale_sources, vec!["s1".to_string()]);
            assert!(queue.retry_stale_children(&run_id, &outcome.stale_sources, fixture.now));
            let dispatched = queue.try_dispatch(fixture.now).expect("重跑 s1 检测");
            let report = TaskReport {
                task_id: dispatched.task.task_id.clone(),
                generation: dispatched.task.generation,
                disposition: TaskDisposition::Done,
                stats: TaskStats::default(),
                samples: vec![sample.clone()],
                note: None,
            };
            let finished = queue.finish(
                &dispatched.task.task_id,
                dispatched.task.generation,
                report,
                fixture.now,
            );
            assert_eq!(finished.parent_ready.as_deref(), Some(run_id.as_str()));
        }
        let outcome = commit_parent_outcome(&fixture.state, &run_id, fixture.now).await;
        assert_eq!(outcome.report.disposition, TaskDisposition::Done);
        assert!(outcome.stale_sources.is_empty());
        assert!(outcome
            .report
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("s1"));
        assert!(
            fixture.state.snapshot().groups.is_empty(),
            "旧孤儿结果不得恢复频道"
        );
        let updated = fixture.result("sync:s1:k1").expect("原结果行");
        assert_eq!(updated.action, "removed");
        assert_eq!(updated.source_generation, 1);
    }

    #[tokio::test]
    async fn orphan_source_removed_result_recheck_fail_marks_rejected() {
        let config = base_config();
        let fixture = Fixture::new(config);
        let state = fixture.seed_state("s1", "inc", 1);
        let previous = orphan_result_row("source_removed", fixture.now);
        fixture.put_result(&previous);
        let scope = RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k1".into(),
        };
        let sample = orphan_sample(
            &fixture,
            &state,
            &previous,
            SampleOutcome::Fail,
            fixture.now - 10,
        );
        let mut samples_by_slot = HashMap::new();
        samples_by_slot.insert(SlotKey::Source("s1".into()), vec![sample]);
        let (_run_id, report) = feed_parent(&fixture, scope, false, samples_by_slot).await;
        assert_eq!(report.disposition, TaskDisposition::Done);
        let updated = fixture.result("sync:s1:k1").expect("结果行");
        assert_eq!(updated.action, "rejected");
        assert_eq!(updated.attempts, 1);
        assert!(
            fixture.state.snapshot().groups.is_empty(),
            "失败不得恢复分组"
        );
    }
}
