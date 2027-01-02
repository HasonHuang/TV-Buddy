//! 配置变更联动钩子：事务内分类与无探测 flush。
//!
//! 设计见 `docs/superpowers/specs/2026-12-15-quality-task-queue-design.md` §12。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rusqlite::Transaction;

use crate::{
    config::model::{Config, PlaylistSource, QualityOverride},
    quality::{
        admission::{candidate_rules, rule_hash, url_hash_hex, ProbeSignature},
        cache::ProbeCacheKey,
        exempt,
        identity::{self, PendingKind, PENDING_PAYLOAD_VERSION},
        rules::{effective_rules, EffectiveRules},
        store::QualityResult,
        task_store::{GuardScope, PendingPayload, PendingRow, SourceState, TaskStore},
    },
    state::{AppState, ConfigWriteMode},
    subscription,
};

/// 事务内钩子输入。
pub struct HookContext<'a> {
    pub old: &'a Config,
    pub new: &'a mut Config,
    pub mode: ConfigWriteMode,
    pub now: i64,
    pub ffprobe_ready: bool,
}

/// 配置写入产生的提交前/提交后副作用。
#[derive(Debug, Default)]
pub struct HookEffects {
    pub results: Vec<QualityResult>,
    pub delete_keys: Vec<String>,
    pub cancelled_sources: Vec<String>,
    pub cancel_all: bool,
    pub cancel_manual_channels: Vec<(String, String)>,
    /// 配置提交前需清理的手工频道内存隐藏状态。
    pub forget_manual_quality: Vec<(String, String)>,
    pub reconfigure_workers: bool,
    pub reconfigure_runtime: bool,
    /// 关闭缓存、ttl=0、关闭质量、队列回滚或全量替换等需递增缓存代次。
    pub cache_epoch_bump: bool,
    /// 按源清理时收集到的可定位探测缓存 key。
    pub cache_remove_keys: Vec<ProbeCacheKey>,
}

/// 两份配置的序列化内容是否一致。用于快速跳过无变更编辑。
pub(crate) fn config_equal(left: &Config, right: &Config) -> bool {
    match (serde_json::to_vec(left), serde_json::to_vec(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// 源级变更分类。判断顺序与 Spec §12.2 表格一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseKind {
    Removed,
    New,
    Disabled,
    UrlReplaced,
    Planning,
    Normal,
}

/// 免检变更对源的影响。
#[derive(Debug, Default)]
struct ExemptDelta {
    becoming_rows: Vec<PendingRow>,
    restored_rows: Vec<PendingRow>,
    becoming_channel: bool,
    raw_becoming: bool,
    active: bool,
}

struct SourcePlan {
    source_id: String,
    kind: BaseKind,
    rules_changed: bool,
    exempt: ExemptDelta,
    pending_rows: Vec<PendingRow>,
}

/// 在配置写入事务内应用 §12.2 联动矩阵。
pub fn apply_config_effects(
    tx: &Transaction<'_>,
    ctx: HookContext<'_>,
) -> anyhow::Result<HookEffects> {
    let now = ctx.now;
    if ctx.mode == ConfigWriteMode::Edit && config_equal(ctx.old, ctx.new) {
        let reconcile = crate::quality::manual::reconcile_tx(tx, ctx.old, ctx.new, now)?;
        return Ok(HookEffects {
            cancel_manual_channels: reconcile.cancel,
            forget_manual_quality: reconcile.forget,
            ..HookEffects::default()
        });
    }
    let probe_changed = ProbeSignature::from_config(ctx.old, ctx.ffprobe_ready)
        != ProbeSignature::from_config(ctx.new, ctx.ffprobe_ready);
    let queue_rollback = ctx.old.quality.queue_enabled && !ctx.new.quality.queue_enabled;
    let quality_disabled = ctx.old.quality.enabled && !ctx.new.quality.enabled;
    let cache_disabled =
        ctx.old.quality.probe_cache_enabled && !ctx.new.quality.probe_cache_enabled;
    let cache_zero_ttl =
        ctx.new.quality.probe_cache_ttl_secs == 0 && ctx.old.quality.probe_cache_ttl_secs != 0;
    let mut effects = HookEffects {
        reconfigure_workers: ctx.old.quality.worker_count != ctx.new.quality.worker_count
            || ctx.old.quality.concurrency != ctx.new.quality.concurrency,
        reconfigure_runtime: probe_changed
            || ctx.old.quality.concurrency != ctx.new.quality.concurrency
            || ctx.old.quality.probe_concurrency != ctx.new.quality.probe_concurrency
            || ctx.old.quality.ffprobe_sample_kb != ctx.new.quality.ffprobe_sample_kb,
        cache_epoch_bump: cache_disabled || cache_zero_ttl || quality_disabled || queue_rollback,
        ..HookEffects::default()
    };

    if ctx.mode == ConfigWriteMode::ReplaceAll {
        let mut effects = apply_replace_all(tx, &ctx, now, effects)?;
        let reconcile = crate::quality::manual::reconcile_tx(tx, ctx.old, ctx.new, now)?;
        effects.cancel_manual_channels.extend(reconcile.cancel);
        effects.forget_manual_quality.extend(reconcile.forget);
        return Ok(effects);
    }

    let old_sources: HashMap<String, PlaylistSource> = ctx
        .old
        .playlist
        .sources
        .iter()
        .map(|source| (source.id.clone(), source.clone()))
        .collect();
    let new_sources: HashMap<String, PlaylistSource> = ctx
        .new
        .playlist
        .sources
        .iter()
        .map(|source| (source.id.clone(), source.clone()))
        .collect();
    let new_plan_hashes: HashMap<String, String> = ctx
        .new
        .playlist
        .sources
        .iter()
        .map(|source| (source.id.clone(), identity::plan_hash(ctx.new, source)))
        .collect();
    let mut source_ids: Vec<String> = Vec::new();
    for source in &ctx.old.playlist.sources {
        if !source_ids.contains(&source.id) {
            source_ids.push(source.id.clone());
        }
    }
    for source in &ctx.new.playlist.sources {
        if !source_ids.contains(&source.id) {
            source_ids.push(source.id.clone());
        }
    }

    let quality_enabled = !ctx.old.quality.enabled && ctx.new.quality.enabled;
    let normal_quality = ctx.old.quality.enabled && ctx.new.quality.enabled && !queue_rollback;
    let global_rules_changed = ctx.old.quality.rules != ctx.new.quality.rules
        || ctx.old.quality.stale_keep_secs != ctx.new.quality.stale_keep_secs;

    let all_pending = TaskStore::all_pending_tx(tx, None)?;
    let mut pending_by_source: HashMap<String, Vec<PendingRow>> = HashMap::new();
    for row in &all_pending {
        pending_by_source
            .entry(row.source_id.clone())
            .or_default()
            .push(row.clone());
    }

    let mut plans: Vec<SourcePlan> = Vec::with_capacity(source_ids.len());
    for source_id in &source_ids {
        let old_source = old_sources.get(source_id);
        let new_source = new_sources.get(source_id);
        let kind = match (old_source, new_source) {
            (Some(_), None) => BaseKind::Removed,
            (None, Some(_)) => BaseKind::New,
            (Some(old_source), Some(new_source)) => {
                if source_disabled_or_left_sync(ctx.old, ctx.new, source_id, old_source, new_source)
                {
                    BaseKind::Disabled
                } else if old_source.url != new_source.url {
                    BaseKind::UrlReplaced
                } else if source_planning_changed(ctx.old, ctx.new, old_source, new_source) {
                    BaseKind::Planning
                } else {
                    BaseKind::Normal
                }
            }
            (None, None) => continue,
        };
        let pending_rows = pending_by_source
            .get(source_id)
            .cloned()
            .unwrap_or_default();
        let (rules_changed, exempt) = match (kind, old_source, new_source) {
            (BaseKind::Normal, Some(old_source), Some(new_source)) if normal_quality => {
                let rules_changed = global_rules_changed
                    || probe_changed
                    || source_local_rules_changed(
                        ctx.old, ctx.new, old_source, new_source, source_id,
                    );
                let exempt = compute_exempt_delta(
                    ctx.old,
                    ctx.new,
                    old_source,
                    new_source,
                    source_id,
                    &pending_rows,
                );
                (rules_changed, exempt)
            }
            _ => (false, ExemptDelta::default()),
        };
        plans.push(SourcePlan {
            source_id: source_id.clone(),
            kind,
            rules_changed,
            exempt,
            pending_rows,
        });
    }

    let mut bumped: HashSet<String> = HashSet::new();
    for plan in &plans {
        match plan.kind {
            BaseKind::Removed => {
                TaskStore::clear_source_pending_tx(tx, &plan.source_id)?;
                TaskStore::clear_source_ledger_tx(tx, &plan.source_id)?;
                TaskStore::delete_source_state_tx(tx, &plan.source_id)?;
                push_cancelled(&mut effects.cancelled_sources, &plan.source_id);
                if let Some(old_source) = old_sources.get(&plan.source_id) {
                    collect_source_cache_keys(
                        &mut effects,
                        ctx.old,
                        old_source,
                        &plan.pending_rows,
                        ctx.ffprobe_ready,
                    );
                }
            }
            BaseKind::New => {
                let plan_hash = new_plan_hashes
                    .get(&plan.source_id)
                    .cloned()
                    .unwrap_or_default();
                let state = fresh_state(&plan.source_id, &plan_hash, now, now);
                put_fresh_state_tx(tx, &state)?;
                bumped.insert(plan.source_id.clone());
            }
            BaseKind::Disabled => {
                let plan_hash = new_plan_hashes
                    .get(&plan.source_id)
                    .cloned()
                    .unwrap_or_default();
                apply_bump_tx(tx, &plan.source_id, &plan_hash, true, now, &mut bumped)?;
                TaskStore::clear_source_pending_tx(tx, &plan.source_id)?;
                TaskStore::clear_source_ledger_tx(tx, &plan.source_id)?;
                clear_recovery_tx(tx, &plan.source_id)?;
                push_cancelled(&mut effects.cancelled_sources, &plan.source_id);
                if let Some(old_source) = old_sources.get(&plan.source_id) {
                    collect_source_cache_keys(
                        &mut effects,
                        ctx.old,
                        old_source,
                        &plan.pending_rows,
                        ctx.ffprobe_ready,
                    );
                }
            }
            BaseKind::UrlReplaced => {
                TaskStore::clear_source_pending_tx(tx, &plan.source_id)?;
                TaskStore::clear_source_ledger_tx(tx, &plan.source_id)?;
                let plan_hash = new_plan_hashes
                    .get(&plan.source_id)
                    .cloned()
                    .unwrap_or_default();
                let state = fresh_state(&plan.source_id, &plan_hash, now, now);
                put_fresh_state_tx(tx, &state)?;
                bumped.insert(plan.source_id.clone());
                effects.cache_epoch_bump = true;
                push_cancelled(&mut effects.cancelled_sources, &plan.source_id);
            }
            BaseKind::Planning => {
                let plan_hash = new_plan_hashes
                    .get(&plan.source_id)
                    .cloned()
                    .unwrap_or_default();
                apply_bump_tx(tx, &plan.source_id, &plan_hash, true, now, &mut bumped)?;
                TaskStore::clear_source_pending_tx(tx, &plan.source_id)?;
                set_resync_due_tx(tx, &plan.source_id, now)?;
                push_cancelled(&mut effects.cancelled_sources, &plan.source_id);
            }
            BaseKind::Normal => {
                let plan_hash = new_plan_hashes
                    .get(&plan.source_id)
                    .cloned()
                    .unwrap_or_default();
                if plan.rules_changed {
                    apply_bump_tx(tx, &plan.source_id, &plan_hash, false, now, &mut bumped)?;
                    if !plan.pending_rows.is_empty() {
                        let mut fingerprints: Vec<(i64, String)> = Vec::new();
                        for row in &plan.pending_rows {
                            if row.payload_version != PENDING_PAYLOAD_VERSION {
                                tracing::warn!(
                                    pending_id = row.id,
                                    source_id = %plan.source_id,
                                    version = row.payload_version,
                                    "pending 载荷版本不受支持；删除并标记重新同步"
                                );
                                TaskStore::delete_pending_tx(tx, row.id)?;
                                set_resync_due_tx(tx, &plan.source_id, now)?;
                                continue;
                            }
                            let Some(payload) = pending_payload(row) else {
                                tracing::warn!(
                                    pending_id = row.id,
                                    source_id = %plan.source_id,
                                    "pending 载荷损坏；删除并标记重新同步"
                                );
                                TaskStore::delete_pending_tx(tx, row.id)?;
                                set_resync_due_tx(tx, &plan.source_id, now)?;
                                continue;
                            };
                            let value = identity::pending_candidate_fingerprint(
                                ctx.new,
                                row,
                                &payload,
                                ctx.ffprobe_ready,
                            );
                            let fingerprint = if value.is_empty() {
                                row.candidate_fingerprint.clone()
                            } else {
                                value
                            };
                            fingerprints.push((row.id, fingerprint));
                        }
                        TaskStore::reset_pending_for_reprobe_tx(
                            tx,
                            &plan.source_id,
                            &fingerprints,
                            now,
                        )?;
                    }
                    push_cancelled(&mut effects.cancelled_sources, &plan.source_id);
                }
                if plan.exempt.active {
                    apply_bump_tx(tx, &plan.source_id, &plan_hash, false, now, &mut bumped)?;
                    if let Some(old_source) = old_sources.get(&plan.source_id) {
                        collect_source_cache_keys(
                            &mut effects,
                            ctx.old,
                            old_source,
                            &plan.pending_rows,
                            ctx.ffprobe_ready,
                        );
                    }
                    for row in &plan.exempt.restored_rows {
                        TaskStore::delete_pending_tx(tx, row.id)?;
                    }
                    if plan.exempt.becoming_rows.is_empty() {
                        TaskStore::clear_source_ledger_tx(tx, &plan.source_id)?;
                    } else {
                        let (results, mut delete_keys) = flush_rows_tx(
                            tx,
                            ctx.new,
                            &plan.source_id,
                            &plan.exempt.becoming_rows,
                            now,
                            ctx.ffprobe_ready,
                            true,
                        )?;
                        effects.results.extend(results);
                        effects.delete_keys.append(&mut delete_keys);
                    }
                    if !plan.exempt.becoming_rows.is_empty()
                        || plan.exempt.becoming_channel
                        || plan.exempt.raw_becoming
                    {
                        push_cancelled(&mut effects.cancelled_sources, &plan.source_id);
                    }
                }
            }
        }
    }

    if quality_disabled || queue_rollback {
        // 质量关闭清空账本；仅队列回滚保留账本（Spec §14.3）。
        flush_all_pending_tx(
            tx,
            ctx.new,
            now,
            ctx.ffprobe_ready,
            quality_disabled,
            quality_disabled,
            &mut bumped,
            &mut effects,
        )?;
        effects.cancel_all = true;
        effects.cache_epoch_bump = true;
        if queue_rollback {
            effects.reconfigure_workers = true;
        }
    }
    if quality_enabled {
        reenable_quality_tx(tx, &new_plan_hashes, &old_sources, now, &mut bumped)?;
    }

    let reconcile = crate::quality::manual::reconcile_tx(tx, ctx.old, ctx.new, now)?;
    effects.cancel_manual_channels.extend(reconcile.cancel);
    effects.forget_manual_quality.extend(reconcile.forget);
    effects.delete_keys.sort();
    effects.delete_keys.dedup();
    Ok(effects)
}

/// 仅调整分组或频道顺序后，把源状态与 pending 的计划指纹对齐到新配置。
///
/// 不改变代次、incarnation 或 resync_due。顺序变化不改变源计划语义，
/// 但 `plan_hash` 包含数组顺序；不同步会让后续准入与同步误判为计划变更。
pub(crate) fn realign_plan_hashes_for_order_tx(
    tx: &Transaction<'_>,
    config: &Config,
    now: i64,
) -> anyhow::Result<()> {
    for source in &config.playlist.sources {
        let plan_hash = identity::plan_hash(config, source);
        tx.execute(
            "UPDATE quality_source_state SET plan_hash = ?2, updated_at = ?3 \
             WHERE source_id = ?1 AND plan_hash != ?2",
            rusqlite::params![source.id.as_str(), plan_hash.as_str(), now],
        )?;
        tx.execute(
            "UPDATE quality_pending SET plan_hash = ?2, updated_at = ?3 \
             WHERE source_id = ?1 AND plan_hash != ?2",
            rusqlite::params![source.id.as_str(), plan_hash.as_str(), now],
        )?;
    }
    Ok(())
}

/// 配置提交后、仍持有 `admission_lock` 时执行队列取消与运行时重建。
pub fn apply_post_commit(state: &AppState, effects: &HookEffects, config: &Config) {
    if effects.cancel_all {
        state.quality_queue.clear_all();
    } else {
        for source_id in &effects.cancelled_sources {
            state.quality_queue.cancel_source(source_id);
        }
        for (gid, cid) in &effects.cancel_manual_channels {
            state.quality_queue.cancel_manual_channel(gid, cid);
        }
    }
    if effects.reconfigure_workers {
        tracing::debug!(
            worker_count = config.quality.worker_count,
            concurrency = config.quality.concurrency,
            "质量 worker 数在控制循环中按新配置调整"
        );
    }
    if effects.reconfigure_runtime {
        state.probe_runtime.reconfigure(config);
    }
    apply_cache_effects(&state.probe_cache, effects, config);
}

/// 在替换配置快照前清理不再有效的手工频道内存状态。
///
/// `delete_keys` 中的手工结果键也要清理，避免数据库行删掉后内存继续隐藏。
pub fn apply_manual_quality_forget(
    state: &AppState,
    effects: &HookEffects,
    delete_keys: &[String],
) {
    for (gid, cid) in &effects.forget_manual_quality {
        state.quality.forget(gid, cid);
    }
    for key in delete_keys {
        let Some(rest) = key.strip_prefix("channel:") else {
            continue;
        };
        let Some((gid, cid)) = rest.split_once('/') else {
            continue;
        };
        state.quality.forget(gid, cid);
    }
}

/// 把配置变更联动应用到进程级探测缓存。
///
/// 先按新配置调整开关、TTL 与容量；若钩子要求递增代次但 configure 未清空
/// （例如队列回滚或全量替换），再清空并递增一次。
pub(crate) fn apply_cache_effects(
    cache: &crate::quality::cache::ProbeCache,
    effects: &HookEffects,
    config: &Config,
) {
    let enabled = config.quality.probe_cache_enabled && config.quality.enabled;
    let bumped_by_configure = cache.configure(
        enabled,
        config.quality.probe_cache_ttl_secs,
        config.quality.probe_cache_max_entries,
    );
    let epoch_bumped = if effects.cache_epoch_bump && !bumped_by_configure {
        cache.clear_and_bump_epoch();
        true
    } else {
        bumped_by_configure
    };
    if epoch_bumped {
        tracing::info!(epoch = cache.epoch(), "探测缓存代次递增");
    }
    if !effects.cache_remove_keys.is_empty() {
        let removed = cache.remove_keys(&effects.cache_remove_keys);
        tracing::debug!(
            keys = effects.cache_remove_keys.len(),
            removed,
            "按配置变更清理探测缓存条目"
        );
    }
}

/// 收集源老化条目的可定位缓存 key：物化频道与 pending 载荷 URL。
fn collect_source_cache_keys(
    effects: &mut HookEffects,
    config: &Config,
    source: &PlaylistSource,
    pending_rows: &[PendingRow],
    ffprobe_ready: bool,
) {
    for group in &config.groups {
        for channel in &group.channels {
            if channel.source_id != source.id {
                continue;
            }
            let candidate =
                crate::quality::commit::materialized_candidate(config, source, group, channel);
            if let Some(key) = crate::quality::gate::probe_cache_key_for_candidate(
                config,
                &candidate,
                ffprobe_ready,
                true,
            ) {
                effects.cache_remove_keys.push(key);
            }
        }
    }
    for row in pending_rows {
        if row.source_id != source.id || row.payload_version != PENDING_PAYLOAD_VERSION {
            continue;
        }
        let Some(payload) = pending_payload(row) else {
            continue;
        };
        let Ok(Some(candidate)) =
            crate::quality::worker::pending_candidate(config, source, row, &payload)
        else {
            continue;
        };
        if let Some(key) = crate::quality::gate::probe_cache_key_for_candidate(
            config,
            &candidate,
            ffprobe_ready,
            false,
        ) {
            effects.cache_remove_keys.push(key);
        }
    }
}

/// 无探测 flush 指定源的 pending。启动恢复与免检变化共用。
///
/// 修改 `config`，返回需要写入的结果（admitted，measured_at=now，cached=false）。
pub fn flush_pending_for_source_tx(
    tx: &Transaction<'_>,
    config: &mut Config,
    source_id: &str,
    now: i64,
    ffprobe_ready: bool,
) -> anyhow::Result<Vec<QualityResult>> {
    let rows = TaskStore::all_pending_tx(tx, Some(source_id))?;
    let (results, delete_keys) =
        flush_rows_tx(tx, config, source_id, &rows, now, ffprobe_ready, true)?;
    for key in delete_keys {
        tx.execute(
            "DELETE FROM quality_results WHERE key = ?1",
            rusqlite::params![key],
        )?;
    }
    Ok(results)
}

fn apply_replace_all(
    tx: &Transaction<'_>,
    ctx: &HookContext<'_>,
    now: i64,
    mut effects: HookEffects,
) -> anyhow::Result<HookEffects> {
    TaskStore::clear_all_pending_ledger_tx(tx)?;
    tx.execute("DELETE FROM quality_source_state", [])?;
    for source in &ctx.new.playlist.sources {
        let plan_hash = identity::plan_hash(ctx.new, source);
        let state = fresh_state(&source.id, &plan_hash, now, now);
        put_fresh_state_tx(tx, &state)?;
    }
    effects.cancel_all = true;
    effects.cache_epoch_bump = true;
    Ok(effects)
}

fn fresh_state(source_id: &str, plan_hash: &str, resync_due: i64, now: i64) -> SourceState {
    SourceState {
        source_id: source_id.to_string(),
        incarnation: uuid::Uuid::new_v4().to_string(),
        generation: 1,
        plan_hash: plan_hash.to_string(),
        resync_due,
        recovery_attempts: 0,
        recovery_next_due: 0,
        updated_at: now,
    }
}

/// 写入全新源状态，并清除该源旧代次结果。
///
/// 新 incarnation 从 generation=1 开始。旧代次结果会在 upsert 比较中
/// 阻止新结果写入，因此必须在同一事务内先删除。手动结果不在清理范围。
pub(crate) fn put_fresh_state_tx(tx: &Transaction<'_>, state: &SourceState) -> anyhow::Result<()> {
    tx.execute(
        "DELETE FROM quality_results WHERE source_id = ?1 AND scope != 'manual'",
        rusqlite::params![state.source_id.as_str()],
    )?;
    TaskStore::put_source_state_tx(tx, state)
}

fn bump_once_tx(
    tx: &Transaction<'_>,
    source_id: &str,
    plan_hash: Option<&str>,
    now: i64,
    bumped: &mut HashSet<String>,
) -> anyhow::Result<u64> {
    if bumped.insert(source_id.to_string()) {
        TaskStore::bump_generation_tx(tx, source_id, plan_hash, now)
    } else {
        let state = TaskStore::source_state_tx(tx, source_id)?
            .ok_or_else(|| anyhow::anyhow!("源状态不存在: {source_id}"))?;
        Ok(state.generation)
    }
}

/// 状态缺失时懒创建；状态存在且本轮未自增时自增一次。
fn apply_bump_tx(
    tx: &Transaction<'_>,
    source_id: &str,
    plan_hash: &str,
    update_plan: bool,
    now: i64,
    bumped: &mut HashSet<String>,
) -> anyhow::Result<u64> {
    if TaskStore::source_state_tx(tx, source_id)?.is_none() {
        let state = fresh_state(source_id, plan_hash, 0, now);
        put_fresh_state_tx(tx, &state)?;
        bumped.insert(source_id.to_string());
        return Ok(1);
    }
    if bumped.contains(source_id) {
        let state = TaskStore::source_state_tx(tx, source_id)?
            .ok_or_else(|| anyhow::anyhow!("源状态不存在: {source_id}"))?;
        return Ok(state.generation);
    }
    bump_once_tx(tx, source_id, update_plan.then_some(plan_hash), now, bumped)
}

fn set_resync_due_tx(tx: &Transaction<'_>, source_id: &str, now: i64) -> anyhow::Result<()> {
    tx.execute(
        "UPDATE quality_source_state SET resync_due = ?1, updated_at = ?2 WHERE source_id = ?3",
        rusqlite::params![now, now, source_id],
    )?;
    Ok(())
}

fn clear_recovery_tx(tx: &Transaction<'_>, source_id: &str) -> anyhow::Result<()> {
    tx.execute(
        "UPDATE quality_source_state SET recovery_attempts = 0, recovery_next_due = 0 \
         WHERE source_id = ?1",
        rusqlite::params![source_id],
    )?;
    Ok(())
}

fn push_cancelled(list: &mut Vec<String>, source_id: &str) {
    if !list.iter().any(|id| id == source_id) {
        list.push(source_id.to_string());
    }
}

fn source_disabled_or_left_sync(
    old: &Config,
    new: &Config,
    source_id: &str,
    old_source: &PlaylistSource,
    new_source: &PlaylistSource,
) -> bool {
    if old_source.enabled && !new_source.enabled {
        return true;
    }
    if old_source.mode == "sync" && new_source.mode != "sync" {
        return true;
    }
    source_detached(old, new, source_id)
}

/// 整源内容已转为手工（频道仍在配置中，但已无归属该源的频道）。
fn source_detached(old: &Config, new: &Config, source_id: &str) -> bool {
    let old_channels: Vec<(&str, &str)> = old
        .groups
        .iter()
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(|channel| channel.source_id == source_id)
                .map(move |channel| (group.id.as_str(), channel.id.as_str()))
        })
        .collect();
    if old_channels.is_empty() {
        return false;
    }
    let new_count = new
        .groups
        .iter()
        .flat_map(|group| group.channels.iter())
        .filter(|channel| channel.source_id == source_id)
        .count();
    if new_count > 0 {
        return false;
    }
    old_channels.iter().any(|(gid, cid)| {
        new.groups.iter().any(|group| {
            group.id == *gid
                && group
                    .channels
                    .iter()
                    .any(|channel| channel.id == *cid && channel.source_id.is_empty())
        })
    })
}

#[derive(PartialEq)]
struct RulePart<'a> {
    min_speed_mib: Option<f64>,
    fallback_speed_mib: Option<f64>,
    max_delay_ms: Option<u64>,
    min_resolution: Option<&'a str>,
    max_resolution: Option<&'a str>,
    resolution_speed_map: Option<&'a BTreeMap<String, f64>>,
    host_cache: Option<bool>,
    stale_keep_secs: Option<u64>,
}

fn rule_part(quality: Option<&QualityOverride>) -> RulePart<'_> {
    match quality {
        None => RulePart {
            min_speed_mib: None,
            fallback_speed_mib: None,
            max_delay_ms: None,
            min_resolution: None,
            max_resolution: None,
            resolution_speed_map: None,
            host_cache: None,
            stale_keep_secs: None,
        },
        Some(quality) => RulePart {
            min_speed_mib: quality.min_speed_mib,
            fallback_speed_mib: quality.fallback_speed_mib,
            max_delay_ms: quality.max_delay_ms,
            min_resolution: quality.min_resolution.as_deref(),
            max_resolution: quality.max_resolution.as_deref(),
            resolution_speed_map: quality.resolution_speed_map.as_ref(),
            host_cache: quality.host_cache,
            stale_keep_secs: quality.stale_keep_secs,
        },
    }
}

fn enabled_part(quality: Option<&QualityOverride>) -> Option<bool> {
    quality.and_then(|quality| quality.enabled)
}

fn group_rules_map<'a>(
    config: &'a Config,
    source: &PlaylistSource,
) -> HashMap<&'a str, RulePart<'a>> {
    config
        .groups
        .iter()
        .filter(|group| identity::related_group(config, group, source))
        .map(|group| (group.id.as_str(), rule_part(group.quality.as_ref())))
        .collect()
}

fn channel_rules_map<'a>(
    config: &'a Config,
    source_id: &str,
) -> HashMap<(&'a str, &'a str), RulePart<'a>> {
    config
        .groups
        .iter()
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(move |channel| channel.source_id == source_id)
                .map(move |channel| {
                    (
                        (group.id.as_str(), channel.id.as_str()),
                        rule_part(channel.quality.as_ref()),
                    )
                })
        })
        .collect()
}

fn group_enabled_map<'a>(
    config: &'a Config,
    source: &PlaylistSource,
) -> HashMap<&'a str, Option<bool>> {
    config
        .groups
        .iter()
        .filter(|group| identity::related_group(config, group, source))
        .map(|group| (group.id.as_str(), enabled_part(group.quality.as_ref())))
        .collect()
}

fn channel_enabled_map<'a>(
    config: &'a Config,
    source_id: &str,
) -> HashMap<(&'a str, &'a str), Option<bool>> {
    config
        .groups
        .iter()
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(move |channel| channel.source_id == source_id)
                .map(move |channel| {
                    (
                        (group.id.as_str(), channel.id.as_str()),
                        enabled_part(channel.quality.as_ref()),
                    )
                })
        })
        .collect()
}

fn source_planning_changed(
    old: &Config,
    new: &Config,
    old_source: &PlaylistSource,
    new_source: &PlaylistSource,
) -> bool {
    identity::plan_hash(old, old_source) != identity::plan_hash(new, new_source)
}

fn source_local_rules_changed(
    old: &Config,
    new: &Config,
    old_source: &PlaylistSource,
    new_source: &PlaylistSource,
    source_id: &str,
) -> bool {
    if rule_part(old_source.quality.as_ref()) != rule_part(new_source.quality.as_ref()) {
        return true;
    }
    if group_rules_map(old, old_source) != group_rules_map(new, new_source) {
        return true;
    }
    channel_rules_map(old, source_id) != channel_rules_map(new, source_id)
}

fn source_exempt_config_changed(
    old: &Config,
    new: &Config,
    old_source: &PlaylistSource,
    new_source: &PlaylistSource,
    source_id: &str,
) -> bool {
    if enabled_part(old_source.quality.as_ref()) != enabled_part(new_source.quality.as_ref()) {
        return true;
    }
    if old_source.quality_groups != new_source.quality_groups
        || old_source.quality_channels != new_source.quality_channels
    {
        return true;
    }
    if group_enabled_map(old, old_source) != group_enabled_map(new, new_source) {
        return true;
    }
    channel_enabled_map(old, source_id) != channel_enabled_map(new, source_id)
}

fn to_false(old: Option<bool>, new: Option<bool>) -> bool {
    new == Some(false) && old != Some(false)
}

fn exempt_raw_becoming(
    old: &Config,
    new: &Config,
    old_source: &PlaylistSource,
    new_source: &PlaylistSource,
    source_id: &str,
) -> bool {
    if to_false(
        enabled_part(old_source.quality.as_ref()),
        enabled_part(new_source.quality.as_ref()),
    ) {
        return true;
    }
    for (key, new_value) in &new_source.quality_groups {
        if to_false(
            old_source.quality_groups.get(key).copied(),
            Some(*new_value),
        ) {
            return true;
        }
    }
    for (key, new_value) in &new_source.quality_channels {
        if to_false(
            old_source.quality_channels.get(key).copied(),
            Some(*new_value),
        ) {
            return true;
        }
    }
    let old_groups = group_enabled_map(old, old_source);
    let new_groups = group_enabled_map(new, new_source);
    for (gid, new_value) in &new_groups {
        let old_value = old_groups.get(gid).copied().flatten();
        if to_false(old_value, *new_value) {
            return true;
        }
    }
    let old_channels = channel_enabled_map(old, source_id);
    let new_channels = channel_enabled_map(new, source_id);
    for (key, new_value) in &new_channels {
        let old_value = old_channels.get(key).copied().flatten();
        if to_false(old_value, *new_value) {
            return true;
        }
    }
    false
}

fn pending_payload(row: &PendingRow) -> Option<PendingPayload> {
    serde_json::from_str(&row.payload).ok()
}

pub(crate) fn pending_is_exempt(
    config: &Config,
    source: &PlaylistSource,
    row: &PendingRow,
    payload: &PendingPayload,
) -> bool {
    match row.kind {
        PendingKind::New => {
            let target = identity::pending_target_group(config, source, &payload.group);
            exempt::candidate(
                source,
                target,
                &payload.channel.source_group,
                &payload.channel.rule_key,
                &payload.channel.url,
            )
            .is_some()
        }
        PendingKind::UrlChange => {
            let located = identity::locate_existing_channel(config, source, row);
            located.is_some_and(|(group, channel)| {
                exempt::channel_with_source(Some(source), group, channel).is_some()
            })
        }
    }
}

fn compute_channel_exempt_delta(old: &Config, new: &Config, source_id: &str) -> (bool, bool) {
    let mut old_status: HashMap<(&str, &str), bool> = HashMap::new();
    for group in &old.groups {
        for channel in &group.channels {
            if channel.source_id == source_id {
                old_status.insert(
                    (group.id.as_str(), channel.id.as_str()),
                    exempt::channel(old, group, channel).is_some(),
                );
            }
        }
    }
    let mut becoming = false;
    let mut restored = false;
    for group in &new.groups {
        for channel in &group.channels {
            if channel.source_id != source_id {
                continue;
            }
            let key = (group.id.as_str(), channel.id.as_str());
            let Some(&was_exempt) = old_status.get(&key) else {
                continue;
            };
            let is_exempt = exempt::channel(new, group, channel).is_some();
            if was_exempt != is_exempt {
                if is_exempt {
                    becoming = true;
                } else {
                    restored = true;
                }
            }
        }
    }
    (becoming, restored)
}

fn compute_exempt_delta(
    old: &Config,
    new: &Config,
    old_source: &PlaylistSource,
    new_source: &PlaylistSource,
    source_id: &str,
    pending_rows: &[PendingRow],
) -> ExemptDelta {
    let config_changed = source_exempt_config_changed(old, new, old_source, new_source, source_id);
    let (becoming_channel, restored_channel) = compute_channel_exempt_delta(old, new, source_id);
    let mut becoming_rows = Vec::new();
    let mut restored_rows = Vec::new();
    for row in pending_rows {
        let Some(payload) = pending_payload(row) else {
            continue;
        };
        let old_exempt = pending_is_exempt(old, old_source, row, &payload);
        let new_exempt = pending_is_exempt(new, new_source, row, &payload);
        if old_exempt != new_exempt {
            if new_exempt {
                becoming_rows.push(row.clone());
            } else {
                restored_rows.push(row.clone());
            }
        }
    }
    let raw_becoming = exempt_raw_becoming(old, new, old_source, new_source, source_id);
    let active = config_changed
        || becoming_channel
        || restored_channel
        || !becoming_rows.is_empty()
        || !restored_rows.is_empty();
    ExemptDelta {
        becoming_rows,
        restored_rows,
        becoming_channel,
        raw_becoming,
        active,
    }
}

fn locate_applied_channel(
    config: &Config,
    source_id: &str,
    row: &PendingRow,
    payload: &PendingPayload,
) -> Option<(String, String)> {
    if row.kind == PendingKind::UrlChange {
        if let Some(group) = config
            .groups
            .iter()
            .find(|group| group.id == row.existing_gid)
        {
            if let Some(channel) = group
                .channels
                .iter()
                .find(|channel| channel.id == row.existing_cid)
            {
                return Some((group.id.clone(), channel.id.clone()));
            }
        }
        if !row.existing_key.is_empty() {
            for group in &config.groups {
                if let Some(channel) = group.channels.iter().find(|channel| {
                    channel.source_id == source_id && channel.source_key == row.existing_key
                }) {
                    return Some((group.id.clone(), channel.id.clone()));
                }
            }
        }
    }
    if let Some(group) = config.groups.iter().find(|group| {
        group.channels.iter().any(|channel| {
            channel.source_id == source_id && channel.source_key == payload.channel.key
        })
    }) {
        if let Some(channel) = group.channels.iter().find(|channel| {
            channel.source_id == source_id && channel.source_key == payload.channel.key
        }) {
            return Some((group.id.clone(), channel.id.clone()));
        }
    }
    None
}

fn flushed_rules(
    config: &Config,
    source: &PlaylistSource,
    gid: &str,
    cid: &str,
    payload: &PendingPayload,
) -> EffectiveRules {
    if let Some(group) = config.group(gid) {
        if let Some(channel) = group.channels.iter().find(|channel| channel.id == cid) {
            return effective_rules(config, group, channel);
        }
    }
    let target = subscription::find_target_group(&config.groups, source, &payload.group)
        .map(|index| &config.groups[index]);
    candidate_rules(config, source, None, target)
}

/// flush 指定 pending 行；按新配置定向 apply 并返回结果与需要删除的旧结果键。
fn flush_rows_tx(
    tx: &Transaction<'_>,
    config: &mut Config,
    source_id: &str,
    rows: &[PendingRow],
    now: i64,
    ffprobe_ready: bool,
    clear_ledger: bool,
) -> anyhow::Result<(Vec<QualityResult>, Vec<String>)> {
    let mut results = Vec::new();
    let mut delete_keys = Vec::new();
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == source_id)
        .cloned()
    else {
        for row in rows {
            TaskStore::delete_pending_tx(tx, row.id)?;
        }
        if clear_ledger {
            TaskStore::clear_source_ledger_tx(tx, source_id)?;
        }
        return Ok((results, delete_keys));
    };
    let generation = TaskStore::source_state_tx(tx, source_id)?
        .map(|state| state.generation)
        .unwrap_or(0);
    let interval_secs =
        i64::try_from(config.quality.interval_hours.saturating_mul(3_600)).unwrap_or(i64::MAX);
    let probe = ProbeSignature::from_config(config, ffprobe_ready);
    for row in rows {
        if row.payload_version != PENDING_PAYLOAD_VERSION {
            tracing::warn!(
                pending_id = row.id,
                source_id,
                version = row.payload_version,
                "pending 载荷版本不受支持；删除并标记重新同步"
            );
            TaskStore::delete_pending_tx(tx, row.id)?;
            set_resync_due_tx(tx, source_id, now)?;
            continue;
        }
        let payload: PendingPayload = match serde_json::from_str(&row.payload) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::warn!(
                    pending_id = row.id,
                    source_id,
                    %error,
                    "pending 载荷损坏；删除并标记重新同步"
                );
                TaskStore::delete_pending_tx(tx, row.id)?;
                set_resync_due_tx(tx, source_id, now)?;
                continue;
            }
        };
        let planned = &payload.channel;
        let applied = match row.kind {
            PendingKind::New => {
                subscription::apply_new_candidate(config, &source, planned, &payload.group)?
            }
            PendingKind::UrlChange => subscription::apply_url_change(
                config,
                &source,
                &row.existing_key,
                planned,
                &payload.group,
            )?,
        };
        let located = if applied.applied {
            Some((applied.gid.clone(), applied.cid.clone()))
        } else {
            locate_applied_channel(config, source_id, row, &payload)
        };
        let Some((gid, cid)) = located else {
            TaskStore::delete_pending_tx(tx, row.id)?;
            continue;
        };
        if row.kind == PendingKind::UrlChange {
            let new_key = planned.key.as_str();
            let mut migrated = false;
            for (old_key, new) in &applied.migrations {
                if old_key != new {
                    delete_keys.push(format!("sync:{source_id}:{old_key}"));
                    migrated = true;
                }
            }
            if !migrated && !row.existing_key.is_empty() && row.existing_key != new_key {
                delete_keys.push(format!("sync:{source_id}:{}", row.existing_key));
            }
        }
        let rules = flushed_rules(config, &source, &gid, &cid, &payload);
        let result = QualityResult {
            key: format!("sync:{source_id}:{}", planned.key),
            scope: "sync".into(),
            source_id: source_id.to_string(),
            source_key: planned.key.clone(),
            gid,
            cid,
            name: planned.name.clone(),
            target_group: payload.group.name.clone(),
            url_hash: url_hash_hex(&planned.url),
            action: "admitted".into(),
            reason: "pass".into(),
            ok: true,
            delay_ms: None,
            speed_kib: None,
            width: None,
            height: None,
            http_status: None,
            checked_at: now,
            next_check_at: now.saturating_add(interval_secs),
            first_fail_at: None,
            rule_hash: rule_hash(&rules, &probe),
            run_id: String::new(),
            updated_at_ms: 0,
            url: planned.url.clone(),
            measured_at: now,
            cached: false,
            source_generation: generation,
            attempts: 0,
            guard_scope: GuardScope::Source.as_str().into(),
            source_name: planned.source_name.clone(),
            source_group: planned.source_group.clone(),
            tvg_id: planned.tvg_id.clone().unwrap_or_default(),
        };
        results.push(result);
        TaskStore::delete_pending_tx(tx, row.id)?;
    }
    if clear_ledger {
        TaskStore::clear_source_ledger_tx(tx, source_id)?;
    }
    Ok((results, delete_keys))
}

/// flush 全部 pending。`clear_ledger` 为真时同时清理账本；队列回滚保留账本。
#[allow(clippy::too_many_arguments)]
fn flush_all_pending_tx(
    tx: &Transaction<'_>,
    config: &mut Config,
    now: i64,
    ffprobe_ready: bool,
    bump_all: bool,
    clear_ledger: bool,
    bumped: &mut HashSet<String>,
    effects: &mut HookEffects,
) -> anyhow::Result<()> {
    let pending = TaskStore::all_pending_tx(tx, None)?;
    let mut by_source: BTreeMap<String, Vec<PendingRow>> = BTreeMap::new();
    for row in pending {
        by_source
            .entry(row.source_id.clone())
            .or_default()
            .push(row);
    }
    let mut ids: BTreeSet<String> = by_source.keys().cloned().collect();
    if bump_all {
        for source in &config.playlist.sources {
            ids.insert(source.id.clone());
        }
    }
    for source_id in ids {
        let Some(source) = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == source_id)
            .cloned()
        else {
            continue;
        };
        let plan_hash = identity::plan_hash(config, &source);
        let existed = TaskStore::source_state_tx(tx, &source_id)?.is_some();
        if !existed {
            let state = fresh_state(&source_id, &plan_hash, 0, now);
            put_fresh_state_tx(tx, &state)?;
            bumped.insert(source_id.clone());
        } else if !bumped.contains(&source_id) {
            bump_once_tx(tx, &source_id, None, now, bumped)?;
        }
        if let Some(rows) = by_source.get(&source_id) {
            let (results, mut delete_keys) = flush_rows_tx(
                tx,
                config,
                &source_id,
                rows,
                now,
                ffprobe_ready,
                clear_ledger,
            )?;
            effects.results.extend(results);
            effects.delete_keys.append(&mut delete_keys);
        } else if bump_all && clear_ledger {
            TaskStore::clear_source_ledger_tx(tx, &source_id)?;
        }
    }
    if clear_ledger {
        TaskStore::clear_all_pending_ledger_tx(tx)?;
    } else {
        TaskStore::clear_all_pending_tx(tx)?;
    }
    Ok(())
}

fn reenable_quality_tx(
    tx: &Transaction<'_>,
    new_plan_hashes: &HashMap<String, String>,
    old_sources: &HashMap<String, PlaylistSource>,
    now: i64,
    bumped: &mut HashSet<String>,
) -> anyhow::Result<()> {
    TaskStore::clear_all_pending_ledger_tx(tx)?;
    for (source_id, plan_hash) in new_plan_hashes {
        if bumped.contains(source_id) || !old_sources.contains_key(source_id) {
            continue;
        }
        if TaskStore::source_state_tx(tx, source_id)?.is_none() {
            let state = fresh_state(source_id, plan_hash, 0, now);
            put_fresh_state_tx(tx, &state)?;
            bumped.insert(source_id.clone());
        } else {
            bump_once_tx(tx, source_id, None, now, bumped)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use rusqlite::Transaction;
    use serde_json::Value;

    use super::*;
    use crate::{
        config::model::{Channel, Config, Group, NameRule, PlaylistSource, QualityOverride},
        db::{self, SharedConn},
        quality::{
            admission::{rule_hash, url_hash_hex, ProbeSignature},
            cache::{
                probe_cache_key, CacheLookup, CachedProbe, Capabilities, ProbeCache, ProbeCacheKey,
                ProbeKeyInputs,
            },
            identity::{self, PendingKind, PENDING_PAYLOAD_VERSION},
            probe::{ProbeLimits, ProbeMode},
            rules::effective_rules,
            store::{QualityResult, QualityStore},
            task_store::{
                GuardScope, LedgerRow, LedgerStatus, NewPending, PendingPayload, PendingRow,
                PendingState, SourceState, StoredMeasurement, TaskStore,
            },
            worker::{self, AdmissionWork},
        },
        subscription::{PlannedChannel, PlannedGroup},
    };

    const NOW: i64 = 20_000;

    struct Fixture {
        dir: PathBuf,
        conn: SharedConn,
        task_store: TaskStore,
        results: QualityStore,
        cache: ProbeCache,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("tvb-hooks-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("建临时目录");
            let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
            let task_store = TaskStore::new(conn.clone());
            let results = QualityStore::new(conn.clone());
            Self {
                dir,
                conn,
                task_store,
                results,
                cache: ProbeCache::new(),
            }
        }

        fn tx<T>(
            &self,
            run: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>,
        ) -> anyhow::Result<T> {
            let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction()?;
            let value = run(&tx)?;
            tx.commit()?;
            Ok(value)
        }

        fn seed_state(&self, state: &SourceState) {
            let state = state.clone();
            self.tx(|tx| TaskStore::put_source_state_tx(tx, &state))
                .expect("写入源状态");
        }

        fn seed_pending(&self, source_id: &str, rows: &[NewPending]) {
            let source_id = source_id.to_string();
            self.tx(|tx| TaskStore::replace_source_pending_tx(tx, &source_id, rows))
                .expect("写入 pending");
        }

        fn seed_ledger(&self, row: &LedgerRow) {
            let row = row.clone();
            self.tx(|tx| TaskStore::ledger_put_tx(tx, &row))
                .expect("写入账本");
        }

        fn seed_result(&self, result: &QualityResult) {
            let result = result.clone();
            self.tx(|tx| self.results.upsert_many_tx(tx, &[result]))
                .expect("写入结果");
        }

        fn apply(
            &self,
            old: &Config,
            new: &mut Config,
            mode: ConfigWriteMode,
            now: i64,
        ) -> HookEffects {
            let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction().expect("开启事务");
            let effects = apply_config_effects(
                &tx,
                HookContext {
                    old,
                    new,
                    mode,
                    now,
                    ffprobe_ready: false,
                },
            )
            .expect("执行钩子");
            tx.commit().expect("提交事务");
            apply_cache_effects(&self.cache, &effects, new);
            effects
        }

        fn state(&self, source_id: &str) -> Option<SourceState> {
            self.task_store.source_state(source_id).expect("查询源状态")
        }

        fn pending(&self, source_id: &str) -> Vec<PendingRow> {
            self.task_store
                .pending_for_source(source_id)
                .expect("查询 pending")
        }

        fn ledger(
            &self,
            source_id: &str,
            incarnation: &str,
            fingerprint: &str,
        ) -> Option<LedgerRow> {
            self.task_store
                .ledger_get(source_id, incarnation, fingerprint)
                .expect("查询账本")
        }

        fn all_ledger_rows(&self) -> Vec<LedgerRow> {
            let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
            let mut stmt = conn
                .prepare(
                    "SELECT source_id, incarnation, candidate_fingerprint, source_key, url_hash, \
                     rule_hash, probe_fingerprint, status, attempts, checked_at, next_check_at, \
                     measurement FROM quality_ledger ORDER BY source_id, candidate_fingerprint",
                )
                .expect("准备账本查询");
            stmt.query_map([], |row| {
                let status_text: String = row.get(7)?;
                Ok(LedgerRow {
                    source_id: row.get(0)?,
                    incarnation: row.get(1)?,
                    candidate_fingerprint: row.get(2)?,
                    source_key: row.get(3)?,
                    url_hash: row.get(4)?,
                    rule_hash: row.get(5)?,
                    probe_fingerprint: row.get(6)?,
                    status: LedgerStatus::parse(&status_text).unwrap_or(LedgerStatus::Measured),
                    attempts: u32::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
                    checked_at: row.get(9)?,
                    next_check_at: row.get(10)?,
                    measurement: row.get(11)?,
                })
            })
            .expect("查询账本")
            .map(|row| row.expect("账本行"))
            .collect()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn source_cfg(id: &str, url: &str) -> PlaylistSource {
        PlaylistSource {
            id: id.into(),
            name: id.into(),
            url: url.into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        }
    }

    fn sync_channel(
        source_id: &str,
        id: &str,
        source_key: &str,
        url: &str,
        name: &str,
        upstream_group: &str,
    ) -> Channel {
        let mut channel = Channel {
            id: id.into(),
            name: name.into(),
            url: url.into(),
            source_id: source_id.into(),
            source_key: source_key.into(),
            sync_follow: true,
            ..Channel::default()
        };
        if !upstream_group.is_empty() {
            channel.extra.insert(
                "group_title".into(),
                Value::String(upstream_group.to_string()),
            );
        }
        channel
    }

    fn sync_group(id: &str, source_id: &str, name: &str, channels: Vec<Channel>) -> Group {
        let mut group = Group {
            id: id.into(),
            name: name.into(),
            origin: "sync".into(),
            source_id: source_id.into(),
            source_group: name.into(),
            channels,
            ..Group::default()
        };
        group
            .extra
            .insert("sync_target".into(), Value::String(format!("group:{name}")));
        group
            .extra
            .insert("sync_name".into(), Value::String(name.to_string()));
        group
    }

    fn base_config() -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.rules.min_speed_mib = 1.0;
        config
            .playlist
            .sources
            .push(source_cfg("s1", "http://up/list.m3u"));
        config
            .playlist
            .sources
            .push(source_cfg("s2", "http://up/list2.m3u"));
        config.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel(
                "s1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "旧频道",
                "体育",
            )],
        ));
        config
    }

    fn state_row(
        source_id: &str,
        incarnation: &str,
        generation: u64,
        plan_hash: &str,
    ) -> SourceState {
        SourceState {
            source_id: source_id.into(),
            incarnation: incarnation.into(),
            generation,
            plan_hash: plan_hash.into(),
            resync_due: 0,
            recovery_attempts: 0,
            recovery_next_due: 0,
            updated_at: 1,
        }
    }

    fn plan_payload(key: &str, url: &str, group_name: &str) -> PendingPayload {
        PendingPayload {
            channel: PlannedChannel {
                key: key.into(),
                id_base: format!("id-{key}"),
                name: format!("频道{key}"),
                source_name: format!("频道{key}"),
                rule_key: format!("url:{}", crate::naming::address_hash(url)),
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
        generation: u64,
    ) -> NewPending {
        let payload = plan_payload(key, url, group_name);
        NewPending {
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: key.into(),
            candidate_fingerprint: format!("old-fp-{key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: state.plan_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 100,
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
        generation: u64,
    ) -> NewPending {
        let payload = plan_payload(planned_key, new_url, group_name);
        NewPending {
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation,
            kind: PendingKind::UrlChange,
            existing_gid: existing_gid.into(),
            existing_cid: existing_cid.into(),
            existing_key: existing_key.into(),
            existing_url_hash: url_hash_hex(old_url),
            planned_key: planned_key.into(),
            candidate_fingerprint: format!("old-fp-{planned_key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: state.plan_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 100,
        }
    }

    fn ledger_row(source_id: &str, incarnation: &str, fingerprint: &str) -> LedgerRow {
        LedgerRow {
            source_id: source_id.into(),
            incarnation: incarnation.into(),
            candidate_fingerprint: fingerprint.into(),
            source_key: format!("key-{fingerprint}"),
            url_hash: format!("url-{fingerprint}"),
            rule_hash: "rule".into(),
            probe_fingerprint: "probe".into(),
            status: LedgerStatus::Admitted,
            attempts: 0,
            checked_at: 1,
            next_check_at: 2,
            measurement: "{}".into(),
        }
    }

    fn admitted_result(key: &str) -> QualityResult {
        QualityResult {
            key: key.into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            action: "admitted".into(),
            ok: true,
            ..QualityResult::default()
        }
    }

    fn generation_result(
        key: &str,
        source_id: &str,
        generation: u64,
        measured_at: i64,
    ) -> QualityResult {
        QualityResult {
            key: key.into(),
            scope: "sync".into(),
            source_id: source_id.into(),
            source_key: key.rsplit(':').next().unwrap_or_default().into(),
            action: "admitted".into(),
            ok: true,
            reason: "pass".into(),
            checked_at: measured_at,
            measured_at,
            source_generation: generation,
            guard_scope: "source".into(),
            ..QualityResult::default()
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

    fn cache_key_n(n: usize) -> ProbeCacheKey {
        let limits = ProbeLimits::for_test();
        let url = format!("http://a/{n}");
        probe_cache_key(&ProbeKeyInputs {
            actual_url: &url,
            resolver_fingerprint: "r0",
            mode: ProbeMode::Speed,
            ffprobe_executed: false,
            ffprobe_ready: false,
            max_resolution_px: None,
            limits: &limits,
            headers: &[],
            proxy_identity: "direct",
        })
    }

    fn channel_cache_key(
        config: &Config,
        source_id: &str,
        gid: &str,
        cid: &str,
    ) -> Option<ProbeCacheKey> {
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == source_id)?;
        let group = config.groups.iter().find(|group| group.id == gid)?;
        let channel = group.channels.iter().find(|channel| channel.id == cid)?;
        let candidate =
            crate::quality::commit::materialized_candidate(config, source, group, channel);
        crate::quality::gate::probe_cache_key_for_candidate(config, &candidate, false, true)
    }

    fn pending_cache_key(
        config: &Config,
        source_id: &str,
        row: &PendingRow,
    ) -> Option<ProbeCacheKey> {
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == source_id)?;
        let payload: PendingPayload = serde_json::from_str(&row.payload).ok()?;
        let candidate =
            crate::quality::worker::pending_candidate(config, source, row, &payload).ok()??;
        crate::quality::gate::probe_cache_key_for_candidate(config, &candidate, false, false)
    }

    fn channel_keys(config: &Config, source_id: &str) -> Vec<String> {
        config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .filter(|channel| channel.source_id == source_id)
            .map(|channel| channel.source_key.clone())
            .collect()
    }

    fn find_channel<'a>(config: &'a Config, source_id: &str, key: &str) -> Option<&'a Channel> {
        config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.source_id == source_id && channel.source_key == key)
    }

    fn is_clean_effects(effects: &HookEffects) -> bool {
        effects.results.is_empty()
            && effects.delete_keys.is_empty()
            && effects.cancelled_sources.is_empty()
            && !effects.cancel_all
            && effects.cancel_manual_channels.is_empty()
            && effects.forget_manual_quality.is_empty()
            && !effects.reconfigure_workers
            && !effects.reconfigure_runtime
            && !effects.cache_epoch_bump
            && effects.cache_remove_keys.is_empty()
    }

    #[test]
    fn planning_fields_edit_deletes_pending_bumps_generation_and_resyncs() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let old_s2 = old.playlist.sources[1].clone();
        let old_plan_s1 = identity::plan_hash(&old, &old_s1);
        let old_plan_s2 = identity::plan_hash(&old, &old_s2);
        let fixture = Fixture::new();
        let state_s1 = state_row("s1", "inc-s1", 3, &old_plan_s1);
        let state_s2 = state_row("s2", "inc-s2", 2, &old_plan_s2);
        fixture.seed_state(&state_s1);
        fixture.seed_state(&state_s2);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state_s1, "k1", "http://up/k1.m3u8", "体育", 3)],
        );
        fixture.seed_pending(
            "s2",
            &[pending_new(&state_s2, "k2", "http://up/k2.m3u8", "新闻", 2)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        fixture.seed_ledger(&ledger_row("s2", "inc-s2", "fp-s2"));
        fixture.seed_result(&admitted_result("sync:s1:k1"));

        let mut new = old.clone();
        new.playlist.sources[0]
            .group_map
            .insert("体育".into(), "资讯".into());

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        let s1 = fixture.state("s1").expect("s1 状态保留");
        assert_eq!(s1.generation, 4);
        assert_eq!(s1.resync_due, NOW);
        assert_eq!(s1.incarnation, "inc-s1");
        assert_eq!(
            s1.plan_hash,
            identity::plan_hash(&new, &new.playlist.sources[0])
        );
        assert!(fixture.pending("s1").is_empty(), "受影响源 pending 清空");
        assert_eq!(fixture.pending("s2").len(), 1, "其他源 pending 保留");
        assert!(
            fixture.ledger("s1", "inc-s1", "fp-s1").is_some(),
            "账本保留"
        );
        assert!(effects.cancelled_sources.contains(&"s1".to_string()));
        assert!(!effects.cancelled_sources.contains(&"s2".to_string()));
        assert!(
            fixture.results.get("sync:s1:k1").unwrap().is_some(),
            "结果保留"
        );
        assert!(effects.results.is_empty());
    }

    #[test]
    fn source_url_replacement_rebuilds_incarnation_and_clears_rows() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let old_s2 = old.playlist.sources[1].clone();
        let old_plan = identity::plan_hash(&old, &old_s1);
        let old_plan_s2 = identity::plan_hash(&old, &old_s2);
        let fixture = Fixture::new();
        let state = state_row("s1", "inc-old", 3, &old_plan);
        let state_s2 = state_row("s2", "inc-s2", 5, &old_plan_s2);
        fixture.seed_state(&state);
        fixture.seed_state(&state_s2);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "体育", 3)],
        );
        fixture.seed_pending(
            "s2",
            &[pending_new(&state_s2, "k2", "http://up/k2.m3u8", "新闻", 5)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-old", "fp-s1"));
        fixture.seed_ledger(&ledger_row("s2", "inc-s2", "fp-s2"));
        fixture.seed_result(&generation_result("sync:s1:k1", "s1", 2, 1_000));
        fixture.seed_result(&generation_result("sync:s2:k2", "s2", 2, 1_000));

        let mut new = old.clone();
        new.playlist.sources[0].url = "http://up/other.m3u".into();

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        let s1 = fixture.state("s1").expect("新状态");
        assert_ne!(s1.incarnation, "inc-old");
        assert_eq!(s1.generation, 1);
        assert_eq!(s1.resync_due, NOW);
        assert_eq!(
            s1.plan_hash,
            identity::plan_hash(&new, &new.playlist.sources[0])
        );
        assert!(fixture.pending("s1").is_empty());
        assert!(fixture.ledger("s1", "inc-old", "fp-s1").is_none());
        assert!(effects.cache_epoch_bump, "URL 替换递增缓存代次");
        assert!(effects.cancelled_sources.contains(&"s1".to_string()));
        assert!(
            fixture.results.get("sync:s1:k1").unwrap().is_none(),
            "重建源的旧代次结果必须删除"
        );
        assert!(
            fixture.results.get("sync:s2:k2").unwrap().is_some(),
            "其他源结果保留"
        );
        fixture.seed_result(&generation_result("sync:s1:k1", "s1", 1, 500));
        let renewed = fixture
            .results
            .get("sync:s1:k1")
            .expect("读取重建结果")
            .expect("generation=1 结果应写入");
        assert_eq!(renewed.source_generation, 1);
        assert_eq!(renewed.measured_at, 500);

        // 同批编辑中的其他源隔离：状态、pending、账本均保持不变。
        let s2 = fixture.state("s2").expect("s2 状态");
        assert_eq!(s2, state_s2, "其他源状态不变");
        assert_eq!(fixture.pending("s2").len(), 1, "其他源 pending 保留");
        assert!(
            fixture.ledger("s2", "inc-s2", "fp-s2").is_some(),
            "其他源账本保留"
        );
        assert!(!effects.cancelled_sources.contains(&"s2".to_string()));
    }

    #[test]
    fn source_removed_disabled_or_mode_change_clears_pending_and_ledger() {
        for scenario in ["removed", "disabled", "mode"] {
            let old = base_config();
            let old_s1 = old.playlist.sources[0].clone();
            let old_plan = identity::plan_hash(&old, &old_s1);
            let fixture = Fixture::new();
            let mut state = state_row("s1", "inc-s1", 3, &old_plan);
            state.recovery_attempts = 2;
            state.recovery_next_due = 77;
            fixture.seed_state(&state);
            fixture.seed_pending(
                "s1",
                &[pending_new(&state, "k1", "http://up/k1.m3u8", "体育", 3)],
            );
            fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
            fixture.seed_result(&admitted_result("sync:s1:k1"));

            let mut new = old.clone();
            match scenario {
                "removed" => new.playlist.sources.retain(|source| source.id != "s1"),
                "disabled" => new.playlist.sources[0].enabled = false,
                _ => new.playlist.sources[0].mode = "aggregate".into(),
            }

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            assert!(fixture.pending("s1").is_empty(), "{scenario}: pending 清空");
            assert!(fixture.all_ledger_rows().is_empty(), "{scenario}: 账本清空");
            assert!(
                effects.cancelled_sources.contains(&"s1".to_string()),
                "{scenario}: 取消该源任务"
            );
            assert!(fixture.results.get("sync:s1:k1").unwrap().is_some());
            match scenario {
                "removed" => assert!(fixture.state("s1").is_none(), "删除源删除状态"),
                _ => {
                    let after = fixture.state("s1").expect("停用保留状态");
                    assert_eq!(after.generation, 4, "{scenario}: 代次加一");
                    assert_eq!(after.incarnation, "inc-s1");
                    assert_eq!(after.recovery_attempts, 0);
                    assert_eq!(after.recovery_next_due, 0);
                }
            }
        }
    }

    #[test]
    fn rules_or_probe_edit_keeps_pending_bumps_generation_and_resets_attempts() {
        for scenario in ["rules", "probe"] {
            let old = base_config();
            let fixture = Fixture::new();
            let old_s1 = old.playlist.sources[0].clone();
            let old_s2 = old.playlist.sources[1].clone();
            let state_s1 = state_row("s1", "inc-s1", 1, &identity::plan_hash(&old, &old_s1));
            let state_s2 = state_row("s2", "inc-s2", 1, &identity::plan_hash(&old, &old_s2));
            fixture.seed_state(&state_s1);
            fixture.seed_state(&state_s2);
            let mut p1 = pending_new(&state_s1, "k1", "http://up/k1.m3u8", "体育", 1);
            p1.attempts = 2;
            p1.state = PendingState::Held;
            p1.guard_scope = GuardScope::All;
            p1.next_due = 50;
            let mut p2 = pending_new(&state_s1, "k2", "http://up/k2.m3u8", "新闻", 1);
            p2.attempts = 1;
            p2.state = PendingState::AwaitingProbe;
            fixture.seed_pending("s1", &[p1, p2]);
            fixture.seed_pending(
                "s2",
                &[pending_new(&state_s2, "k3", "http://up/k3.m3u8", "央视", 1)],
            );
            fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-ledger"));

            let mut new = old.clone();
            if scenario == "rules" {
                new.quality.rules.min_speed_mib = 2.5;
            } else {
                new.quality.timeout_secs = 25;
            }

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            let s1 = fixture.state("s1").unwrap();
            let s2 = fixture.state("s2").unwrap();
            assert_eq!(s1.generation, 2, "{scenario}: s1 代次加一");
            assert_eq!(s2.generation, 2, "{scenario}: s2 代次加一");
            let pending = fixture.pending("s1");
            assert_eq!(pending.len(), 2, "{scenario}: pending 保留");
            for row in &pending {
                assert_eq!(row.generation, 2);
                assert_eq!(row.attempts, 0);
                assert_eq!(row.state, PendingState::AwaitingRetry);
                assert_eq!(row.next_due, NOW);
                assert_ne!(
                    row.candidate_fingerprint,
                    format!("old-fp-{}", row.planned_key)
                );
                assert!(!row.candidate_fingerprint.is_empty());
            }
            let held = pending.iter().find(|row| row.planned_key == "k1").unwrap();
            assert_eq!(held.guard_scope, GuardScope::All, "保留 guard 范围");
            assert!(
                fixture.ledger("s1", "inc-s1", "fp-ledger").is_some(),
                "账本保留"
            );
            assert!(effects.cancelled_sources.contains(&"s1".to_string()));
            assert!(effects.cancelled_sources.contains(&"s2".to_string()));
            assert!(effects.results.is_empty());
        }
    }

    #[test]
    fn scheduling_worker_retention_edits_change_nothing() {
        fn check(mut new: Config, workers: bool, runtime: bool) {
            let old = base_config();
            let fixture = Fixture::new();
            let old_s1 = old.playlist.sources[0].clone();
            let state = state_row("s1", "inc-s1", 3, &identity::plan_hash(&old, &old_s1));
            fixture.seed_state(&state);
            fixture.seed_pending(
                "s1",
                &[pending_new(&state, "k1", "http://up/k1.m3u8", "体育", 3)],
            );
            fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
            fixture.seed_result(&admitted_result("sync:s1:k1"));
            let before_pending = fixture.pending("s1");

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            assert_eq!(fixture.state("s1").unwrap().generation, 3);
            assert_eq!(fixture.state("s1").unwrap().incarnation, "inc-s1");
            assert_eq!(fixture.state("s1").unwrap().resync_due, 0);
            assert_eq!(fixture.pending("s1"), before_pending);
            assert!(fixture.ledger("s1", "inc-s1", "fp-s1").is_some());
            assert!(fixture.results.get("sync:s1:k1").unwrap().is_some());
            assert!(effects.cancelled_sources.is_empty());
            assert!(!effects.cancel_all);
            assert!(effects.results.is_empty());
            assert_eq!(effects.reconfigure_workers, workers);
            assert_eq!(effects.reconfigure_runtime, runtime);
        }

        {
            let mut new = base_config();
            new.quality.interval_hours = 12;
            new.quality.schedule = "cron".into();
            new.quality.cron = "0 3 * * *".into();
            new.quality.result_retention_days = 30;
            check(new, false, false);
        }
        {
            let mut new = base_config();
            new.quality.worker_count = 4;
            check(new, true, false);
        }
        {
            let mut new = base_config();
            new.quality.concurrency = 3;
            check(new, true, true);
        }
        {
            let mut new = base_config();
            new.quality.probe_concurrency = 2;
            check(new, false, true);
        }
    }

    #[test]
    fn quality_disabled_flushes_pending_without_probe() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let old_plan = identity::plan_hash(&old, &old_s1);
        let fixture = Fixture::new();
        let state_s1 = state_row("s1", "inc-s1", 2, &old_plan);
        let state_s2 = state_row("s2", "inc-s2", 2, "plan-s2");
        fixture.seed_state(&state_s1);
        fixture.seed_state(&state_s2);
        fixture.seed_pending(
            "s1",
            &[
                pending_new(&state_s1, "k1", "http://up/k1.m3u8", "新组", 2),
                pending_url_change(
                    &state_s1,
                    "g1",
                    "c1",
                    "oldkey",
                    "http://up/old.m3u8",
                    "newkey",
                    "http://up/new.m3u8",
                    "体育",
                    2,
                ),
            ],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        fixture.seed_ledger(&ledger_row("s2", "inc-s2", "fp-s2"));
        fixture.seed_result(&admitted_result("sync:s1:oldkey"));

        let mut new = old.clone();
        new.quality.enabled = false;

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        let keys = channel_keys(&new, "s1");
        assert!(keys.contains(&"k1".to_string()), "新候选加入配置");
        assert!(keys.contains(&"newkey".to_string()), "URL 变化更新配置");
        assert!(!keys.contains(&"oldkey".to_string()));
        let updated = find_channel(&new, "s1", "newkey").expect("更新后的频道");
        assert_eq!(updated.url, "http://up/new.m3u8");

        assert_eq!(effects.results.len(), 2);
        let s1 = fixture.state("s1").expect("源状态");
        let interval = i64::try_from(new.quality.interval_hours * 3_600).unwrap();
        for key in ["sync:s1:k1", "sync:s1:newkey"] {
            let result = effects
                .results
                .iter()
                .find(|result| result.key == key)
                .unwrap_or_else(|| panic!("缺少结果 {key}"));
            assert_eq!(result.action, "admitted");
            assert!(result.ok);
            assert_eq!(result.measured_at, NOW);
            assert!(!result.cached);
            assert_eq!(result.attempts, 0);
            assert_eq!(result.guard_scope, "source");
            assert_eq!(result.next_check_at, NOW + interval);
            assert_eq!(result.source_generation, s1.generation);
            let source_key = result.source_key.clone();
            let channel = find_channel(&new, "s1", &source_key).expect("结果对应频道");
            assert!(!channel.id.is_empty());
            assert!(!result.gid.is_empty());
            assert!(!result.cid.is_empty());
        }
        assert!(fixture.pending("s1").is_empty());
        assert!(fixture.task_store.all_pending().unwrap().is_empty());
        assert!(fixture.all_ledger_rows().is_empty(), "账本清空");
        assert!(effects.cancel_all);
        assert!(effects.cache_epoch_bump);
        assert!(effects.delete_keys.contains(&"sync:s1:oldkey".to_string()));
    }

    #[test]
    fn candidate_becomes_exempt_flushes_only_affected_candidates() {
        let mut old = Config::default();
        old.quality.enabled = true;
        old.playlist
            .sources
            .push(source_cfg("s1", "http://up/list.m3u"));
        old.playlist
            .sources
            .push(source_cfg("s2", "http://up/list2.m3u"));
        old.groups.push(sync_group(
            "g1",
            "s1",
            "体育",
            vec![sync_channel(
                "s1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "旧频道",
                "体育",
            )],
        ));
        let old_s1 = old.playlist.sources[0].clone();
        let state_s1 = state_row("s1", "inc-s1", 2, &identity::plan_hash(&old, &old_s1));
        let state_s2 = state_row("s2", "inc-s2", 1, "plan-s2");
        let fixture = Fixture::new();
        fixture.seed_state(&state_s1);
        fixture.seed_state(&state_s2);
        let mut kept = pending_new(&state_s1, "k2", "http://up/k2.m3u8", "新闻", 2);
        kept.attempts = 1;
        fixture.seed_pending(
            "s1",
            &[
                pending_new(&state_s1, "k1", "http://up/k1.m3u8", "体育", 2),
                pending_url_change(
                    &state_s1,
                    "g1",
                    "c1",
                    "oldkey",
                    "http://up/old.m3u8",
                    "newkey",
                    "http://up/new.m3u8",
                    "体育",
                    2,
                ),
                kept,
            ],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        fixture.seed_ledger(&ledger_row("s2", "inc-s2", "fp-s2"));

        let mut new = old.clone();
        new.playlist.sources[0]
            .quality_groups
            .insert("体育".into(), false);

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        let keys = channel_keys(&new, "s1");
        assert!(keys.contains(&"k1".to_string()), "免检新候选加入");
        assert!(keys.contains(&"newkey".to_string()), "免检 URL 变化更新");
        assert!(!keys.contains(&"oldkey".to_string()));
        assert!(!keys.contains(&"k2".to_string()), "未受影响候选不写入");

        let pending = fixture.pending("s1");
        assert_eq!(pending.len(), 1, "其他 pending 保留");
        assert_eq!(pending[0].planned_key, "k2");
        assert_eq!(pending[0].attempts, 1);
        let s1 = fixture.state("s1").expect("源状态");
        assert_eq!(s1.generation, 3, "受影响源代次加一");
        assert_eq!(pending[0].generation, 3);
        assert!(effects.cancelled_sources.contains(&"s1".to_string()));
        assert!(!effects.cancelled_sources.contains(&"s2".to_string()));

        assert_eq!(effects.results.len(), 2);
        let interval = i64::try_from(new.quality.interval_hours * 3_600).unwrap();
        for key in ["sync:s1:k1", "sync:s1:newkey"] {
            let result = effects
                .results
                .iter()
                .find(|result| result.key == key)
                .unwrap();
            assert_eq!(result.action, "admitted");
            assert!(result.ok);
            assert_eq!(result.measured_at, NOW);
            assert!(!result.cached);
            assert_eq!(result.attempts, 0);
            assert_eq!(result.guard_scope, "source");
            assert_eq!(result.next_check_at, NOW + interval);
            assert_eq!(result.source_generation, 3);
        }
        assert!(effects.delete_keys.contains(&"sync:s1:oldkey".to_string()));
        assert!(
            fixture.ledger("s1", "inc-s1", "fp-s1").is_none(),
            "受影响源账本清理"
        );
        assert!(
            fixture.ledger("s2", "inc-s2", "fp-s2").is_some(),
            "其他源账本保留"
        );
    }

    #[test]
    fn exemption_reverted_or_quality_reenabled_bumps_generation_without_enqueue() {
        // 免检恢复。
        {
            let mut old = Config::default();
            old.quality.enabled = true;
            old.playlist
                .sources
                .push(source_cfg("s1", "http://up/list.m3u"));
            old.playlist.sources[0]
                .quality_groups
                .insert("体育".into(), false);
            old.groups.push(sync_group(
                "g1",
                "s1",
                "体育",
                vec![sync_channel(
                    "s1",
                    "c1",
                    "oldkey",
                    "http://up/old.m3u8",
                    "旧频道",
                    "体育",
                )],
            ));
            let old_s1 = old.playlist.sources[0].clone();
            let state = state_row("s1", "inc-s1", 2, &identity::plan_hash(&old, &old_s1));
            let fixture = Fixture::new();
            fixture.seed_state(&state);
            fixture.seed_pending(
                "s1",
                &[pending_new(&state, "k1", "http://up/k1.m3u8", "体育", 2)],
            );
            fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));

            let mut new = old.clone();
            new.playlist.sources[0]
                .quality_groups
                .insert("体育".into(), true);

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            let after = fixture.state("s1").expect("源状态");
            assert_eq!(after.generation, 3);
            assert_eq!(after.incarnation, "inc-s1");
            assert!(
                fixture.ledger("s1", "inc-s1", "fp-s1").is_none(),
                "旧账本清理"
            );
            assert!(fixture.pending("s1").is_empty(), "不保留旧 pending");
            assert!(effects.results.is_empty());
            assert!(effects.cancelled_sources.is_empty(), "恢复不取消任务");
            assert!(!effects.cancel_all);
            assert!(effects.cancel_manual_channels.is_empty());
            assert!(effects.delete_keys.is_empty());
        }
        // 质量重新开启。
        {
            let mut old = base_config();
            old.quality.enabled = false;
            let old_s1 = old.playlist.sources[0].clone();
            let old_s2 = old.playlist.sources[1].clone();
            let fixture = Fixture::new();
            let state_s1 = state_row("s1", "inc-s1", 2, &identity::plan_hash(&old, &old_s1));
            let state_s2 = state_row("s2", "inc-s2", 2, &identity::plan_hash(&old, &old_s2));
            fixture.seed_state(&state_s1);
            fixture.seed_state(&state_s2);
            fixture.seed_pending(
                "s1",
                &[pending_new(&state_s1, "k1", "http://up/k1.m3u8", "体育", 2)],
            );
            fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
            fixture.seed_ledger(&ledger_row("s2", "inc-s2", "fp-s2"));

            let mut new = old.clone();
            new.quality.enabled = true;

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            assert_eq!(fixture.state("s1").unwrap().generation, 3);
            assert_eq!(fixture.state("s2").unwrap().generation, 3);
            assert!(fixture.all_ledger_rows().is_empty(), "旧账本清理");
            assert!(
                fixture.task_store.all_pending().unwrap().is_empty(),
                "不创建 pending"
            );
            assert!(effects.results.is_empty());
            assert!(effects.cancelled_sources.is_empty());
            assert!(!effects.cancel_all);
            assert!(effects.cancel_manual_channels.is_empty());
            assert!(effects.delete_keys.is_empty());
        }
    }

    #[test]
    fn full_replace_rebuilds_all_incarnations_and_clears_all_queue_data() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let old_s2 = old.playlist.sources[1].clone();
        let fixture = Fixture::new();
        let state_s1 = state_row("s1", "old-inc-s1", 5, &identity::plan_hash(&old, &old_s1));
        let state_s2 = state_row("s2", "old-inc-s2", 5, &identity::plan_hash(&old, &old_s2));
        fixture.seed_state(&state_s1);
        fixture.seed_state(&state_s2);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state_s1, "k1", "http://up/k1.m3u8", "体育", 5)],
        );
        fixture.seed_pending(
            "s2",
            &[pending_new(&state_s2, "k2", "http://up/k2.m3u8", "新闻", 5)],
        );
        fixture.seed_ledger(&ledger_row("s1", "old-inc-s1", "fp-s1"));
        fixture.seed_ledger(&ledger_row("s2", "old-inc-s2", "fp-s2"));
        fixture.seed_result(&generation_result("sync:s1:k1", "s1", 5, 1_000));
        fixture.seed_result(&generation_result("sync:s2:k2", "s2", 5, 1_000));

        let mut new = base_config();
        new.playlist.sources[0].url = "http://up/restored.m3u".into();
        new.playlist.sources[1]
            .group_map
            .insert("央视".into(), "新闻".into());

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::ReplaceAll, NOW);

        for source in &new.playlist.sources {
            let state = fixture.state(&source.id).expect("新源状态");
            assert_ne!(state.incarnation, format!("old-inc-{}", source.id));
            assert_eq!(state.generation, 1);
            assert_eq!(state.resync_due, NOW);
            assert_eq!(state.plan_hash, identity::plan_hash(&new, source));
            assert_eq!(state.recovery_attempts, 0);
            assert_eq!(state.recovery_next_due, 0);
        }
        assert!(fixture.task_store.all_pending().unwrap().is_empty());
        assert!(fixture.all_ledger_rows().is_empty());
        assert!(effects.cancel_all);
        assert!(effects.cache_epoch_bump);
        assert!(fixture.results.get("sync:s1:k1").unwrap().is_none());
        assert!(fixture.results.get("sync:s2:k2").unwrap().is_none());
        assert!(effects.delete_keys.is_empty());

        fixture.seed_result(&generation_result("sync:s1:k1", "s1", 1, 500));
        let renewed = fixture
            .results
            .get("sync:s1:k1")
            .expect("读取重建结果")
            .expect("generation=1 结果应写入");
        assert_eq!(renewed.source_generation, 1);
        assert_eq!(renewed.measured_at, 500);
    }

    #[test]
    fn reenable_quality_missing_state_clears_stale_results() {
        let mut old = base_config();
        old.quality.enabled = false;
        let fixture = Fixture::new();
        fixture.seed_result(&generation_result("sync:s1:k1", "s1", 2, 1_000));
        fixture.seed_result(&generation_result("sync:s2:k2", "s2", 2, 1_000));

        let mut new = old.clone();
        new.quality.enabled = true;

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        let s1 = fixture.state("s1").expect("s1 状态");
        assert_eq!(s1.generation, 1, "缺失状态建 generation=1");
        assert!(fixture.results.get("sync:s1:k1").unwrap().is_none());
        assert!(fixture.results.get("sync:s2:k2").unwrap().is_none());
        assert!(effects.results.is_empty());

        fixture.seed_result(&generation_result("sync:s1:k1", "s1", 1, 500));
        let renewed = fixture
            .results
            .get("sync:s1:k1")
            .expect("读取重建结果")
            .expect("generation=1 结果应写入");
        assert_eq!(renewed.source_generation, 1);
        assert_eq!(renewed.measured_at, 500);
    }

    #[test]
    fn new_source_and_missing_state_bump_clear_stale_results() {
        // BaseKind::New：新增或同 id 重建的源。
        {
            let old = base_config();
            let old_s1 = old.playlist.sources[0].clone();
            let old_s2 = old.playlist.sources[1].clone();
            let fixture = Fixture::new();
            fixture.seed_state(&state_row(
                "s1",
                "inc-s1",
                2,
                &identity::plan_hash(&old, &old_s1),
            ));
            fixture.seed_state(&state_row(
                "s2",
                "inc-s2",
                2,
                &identity::plan_hash(&old, &old_s2),
            ));
            fixture.seed_result(&generation_result("sync:s3:k3", "s3", 2, 1_000));
            fixture.seed_result(&generation_result("sync:s1:k1", "s1", 2, 1_000));

            let mut new = old.clone();
            new.playlist
                .sources
                .push(source_cfg("s3", "http://up/list3.m3u"));

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            assert!(effects.cancelled_sources.is_empty());
            assert_eq!(fixture.state("s3").expect("新源状态").generation, 1);
            assert!(fixture.results.get("sync:s3:k3").unwrap().is_none());
            assert!(
                fixture.results.get("sync:s1:k1").unwrap().is_some(),
                "其他源结果保留"
            );
            fixture.seed_result(&generation_result("sync:s3:k3", "s3", 1, 500));
            let renewed = fixture
                .results
                .get("sync:s3:k3")
                .expect("读取新结果")
                .expect("generation=1 结果应写入");
            assert_eq!(renewed.source_generation, 1);
        }
        // apply_bump_tx 状态缺失：规划变化建 generation=1。
        {
            let old = base_config();
            let old_s2 = old.playlist.sources[1].clone();
            let fixture = Fixture::new();
            fixture.seed_state(&state_row(
                "s2",
                "inc-s2",
                2,
                &identity::plan_hash(&old, &old_s2),
            ));
            fixture.seed_result(&generation_result("sync:s1:k1", "s1", 2, 1_000));
            fixture.seed_result(&generation_result("sync:s2:k2", "s2", 2, 1_000));

            let mut new = old.clone();
            new.groups[0].channels[0].url = "http://up/changed.m3u8".into();

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            let s1 = fixture.state("s1").expect("s1 状态");
            assert_eq!(s1.generation, 1);
            assert_eq!(s1.resync_due, NOW);
            assert!(effects.cancelled_sources.contains(&"s1".to_string()));
            assert!(fixture.results.get("sync:s1:k1").unwrap().is_none());
            assert!(fixture.results.get("sync:s2:k2").unwrap().is_some());
            fixture.seed_result(&generation_result("sync:s1:k1", "s1", 1, 500));
            let renewed = fixture
                .results
                .get("sync:s1:k1")
                .expect("读取新结果")
                .expect("generation=1 结果应写入");
            assert_eq!(renewed.source_generation, 1);
        }
    }

    #[test]
    fn quality_disabled_missing_state_flush_clears_stale_results() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let synthetic = state_row("s1", "old-inc", 2, &identity::plan_hash(&old, &old_s1));
        let fixture = Fixture::new();
        fixture.seed_pending(
            "s1",
            &[pending_new(
                &synthetic,
                "k1",
                "http://up/k1.m3u8",
                "新组",
                2,
            )],
        );
        fixture.seed_result(&generation_result("sync:s1:k1", "s1", 2, 1_000));
        fixture.seed_result(&generation_result("sync:s2:k2", "s2", 2, 1_000));

        let mut new = old.clone();
        new.quality.enabled = false;

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        let s1 = fixture.state("s1").expect("s1 状态");
        assert_eq!(s1.generation, 1);
        assert!(fixture.results.get("sync:s1:k1").unwrap().is_none());
        assert!(fixture.results.get("sync:s2:k2").unwrap().is_none());
        let flushed = effects
            .results
            .iter()
            .find(|result| result.key == "sync:s1:k1")
            .expect("flush 结果");
        assert_eq!(flushed.source_generation, 1);
        assert_eq!(flushed.measured_at, NOW);

        fixture.seed_result(flushed);
        let stored = fixture
            .results
            .get("sync:s1:k1")
            .expect("读取 flush 结果")
            .expect("generation=1 flush 结果应写入");
        assert_eq!(stored.source_generation, 1);
        assert_eq!(stored.measured_at, NOW);
    }

    #[test]
    fn manual_hide_off_normalizes_result_and_requests_memory_cleanup() {
        let mut old = base_config();
        old.groups.push(Group {
            id: "mg".into(),
            name: "手工组".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "mc".into(),
                name: "手工频道".into(),
                url: "http://up/manual.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let mut new = old.clone();
        new.group_mut("mg").unwrap().offline_on_fail = false;
        let fixture = Fixture::new();
        fixture.seed_result(&QualityResult {
            key: "channel:mg/mc".into(),
            scope: "manual".into(),
            gid: "mg".into(),
            cid: "mc".into(),
            url_hash: url_hash_hex("http://up/manual.m3u8"),
            action: "hidden".into(),
            reason: "unreachable".into(),
            ok: false,
            first_fail_at: Some(10),
            ..QualityResult::default()
        });
        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);
        assert_eq!(
            effects.forget_manual_quality,
            vec![("mg".into(), "mc".into())]
        );
        let row = fixture
            .results
            .get("channel:mg/mc")
            .expect("读取结果")
            .expect("结果存在");
        assert_eq!(row.action, "kept");
        assert_eq!(row.first_fail_at, None);
    }

    #[test]
    fn manual_channel_quality_edit_has_no_hook_effect() {
        let mut old = base_config();
        let mut manual_group = Group {
            id: "mg".into(),
            name: "手工组".into(),
            channels: vec![Channel {
                id: "mc".into(),
                name: "手工频道".into(),
                url: "http://up/manual.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        };
        manual_group.channels[0].quality = Some(QualityOverride {
            min_speed_mib: Some(1.0),
            ..QualityOverride::default()
        });
        old.groups.push(manual_group);
        let old_s1 = old.playlist.sources[0].clone();
        let state = state_row("s1", "inc-s1", 2, &identity::plan_hash(&old, &old_s1));
        let fixture = Fixture::new();
        fixture.seed_state(&state);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "体育", 2)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        fixture.seed_result(&admitted_result("sync:s1:k1"));
        let before_pending = fixture.pending("s1");
        let before_state = fixture.state("s1").unwrap();

        let mut new = old.clone();
        new.group_mut("mg").unwrap().channels[0].quality = Some(QualityOverride {
            enabled: Some(false),
            min_speed_mib: Some(5.0),
            max_delay_ms: Some(500),
            ..QualityOverride::default()
        });

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        assert!(is_clean_effects(&effects), "手动频道质量编辑无副作用");
        assert_eq!(fixture.state("s1").unwrap(), before_state);
        assert_eq!(fixture.pending("s1"), before_pending);
        assert!(fixture.ledger("s1", "inc-s1", "fp-s1").is_some());
        assert!(fixture.results.get("sync:s1:k1").unwrap().is_some());
    }

    #[test]
    fn disabling_queue_rolls_back_by_flushing_pending_and_cancelling_all() {
        let mut old = base_config();
        old.quality.queue_enabled = true;
        let old_s1 = old.playlist.sources[0].clone();
        let old_s2 = old.playlist.sources[1].clone();
        let fixture = Fixture::new();
        let state_s1 = state_row("s1", "inc-s1", 2, &identity::plan_hash(&old, &old_s1));
        let state_s2 = state_row("s2", "inc-s2", 2, &identity::plan_hash(&old, &old_s2));
        fixture.seed_state(&state_s1);
        fixture.seed_state(&state_s2);
        fixture.seed_pending(
            "s1",
            &[
                pending_new(&state_s1, "k1", "http://up/k1.m3u8", "新组", 2),
                pending_url_change(
                    &state_s1,
                    "g1",
                    "c1",
                    "oldkey",
                    "http://up/old.m3u8",
                    "newkey",
                    "http://up/new.m3u8",
                    "体育",
                    2,
                ),
            ],
        );
        fixture.seed_pending(
            "s2",
            &[pending_new(&state_s2, "k2", "http://up/k2.m3u8", "新闻", 2)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        fixture.seed_ledger(&ledger_row("s2", "inc-s2", "fp-s2"));

        let mut new = old.clone();
        new.quality.queue_enabled = false;

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        assert!(channel_keys(&new, "s1").contains(&"k1".to_string()));
        assert!(channel_keys(&new, "s1").contains(&"newkey".to_string()));
        assert!(channel_keys(&new, "s2").contains(&"k2".to_string()));
        assert_eq!(effects.results.len(), 3);
        let interval = i64::try_from(new.quality.interval_hours * 3_600).unwrap();
        for key in ["sync:s1:k1", "sync:s1:newkey", "sync:s2:k2"] {
            let result = effects
                .results
                .iter()
                .find(|result| result.key == key)
                .unwrap_or_else(|| panic!("缺少结果 {key}"));
            assert_eq!(result.action, "admitted");
            assert!(result.ok);
            assert_eq!(result.measured_at, NOW);
            assert!(!result.cached);
            assert_eq!(result.attempts, 0);
            assert_eq!(result.guard_scope, "source");
            assert_eq!(result.next_check_at, NOW + interval);
        }
        assert!(fixture.task_store.all_pending().unwrap().is_empty());
        assert_eq!(fixture.all_ledger_rows().len(), 2, "回滚保留账本");
        assert!(fixture.ledger("s1", "inc-s1", "fp-s1").is_some());
        assert!(fixture.ledger("s2", "inc-s2", "fp-s2").is_some());
        assert!(effects.cancel_all);
        assert!(effects.cache_epoch_bump);
        assert!(effects.reconfigure_workers);
        assert!(fixture.results.get("sync:s1:k1").unwrap().is_none());
    }

    #[test]
    fn queue_rollback_retains_ledger_across_reenable_for_fresh_reuse() {
        let mut old = base_config();
        old.quality.queue_enabled = true;
        let old_s1 = old.playlist.sources[0].clone();
        let old_s2 = old.playlist.sources[1].clone();
        let fixture = Fixture::new();
        let state_s1 = state_row("s1", "inc-s1", 2, &identity::plan_hash(&old, &old_s1));
        let state_s2 = state_row("s2", "inc-s2", 2, &identity::plan_hash(&old, &old_s2));
        let ghost_state = state_row("ghost", "inc-ghost", 1, "plan-ghost");
        fixture.seed_state(&state_s1);
        fixture.seed_state(&state_s2);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state_s1, "k1", "http://up/k1.m3u8", "新组", 2)],
        );
        fixture.seed_pending(
            "ghost",
            &[pending_new(
                &ghost_state,
                "kg",
                "http://up/kg.m3u8",
                "新组",
                1,
            )],
        );
        let mut measured = ledger_row("s1", "inc-s1", "fp-measured");
        measured.status = LedgerStatus::Measured;
        measured.measurement = "{\"reachable\":true,\"probe_error\":false,\"error\":null,\
            \"http_status\":200,\"delay_ms\":10,\"speed_mib\":5.0,\"width\":null,\
            \"height\":null,\"bytes\":128,\"complete\":true}"
            .into();
        let mut rejected = ledger_row("s1", "inc-s1", "fp-rejected");
        rejected.status = LedgerStatus::Rejected;
        let mut expected = vec![
            ledger_row("ghost", "inc-ghost", "fp-ghost"),
            ledger_row("s1", "inc-s1", "fp-admitted"),
            measured,
            rejected,
            ledger_row("s2", "inc-s2", "fp-s2"),
        ];
        for row in &expected {
            fixture.seed_ledger(row);
        }
        expected.sort_by(|left, right| {
            (left.source_id.as_str(), left.candidate_fingerprint.as_str()).cmp(&(
                right.source_id.as_str(),
                right.candidate_fingerprint.as_str(),
            ))
        });

        let mut rolled_back = old.clone();
        rolled_back.quality.queue_enabled = false;
        let effects = fixture.apply(&old, &mut rolled_back, ConfigWriteMode::Edit, NOW);

        assert_eq!(effects.results.len(), 1, "pending 无探测 flush");
        assert!(
            fixture.task_store.all_pending().unwrap().is_empty(),
            "回滚清理全部 pending（含配置中不存在的源）"
        );
        assert_eq!(fixture.all_ledger_rows(), expected, "回滚保留整个账本");
        assert!(fixture.state("ghost").is_none(), "孤儿 pending 不建状态");
        let state_after_rollback = fixture.state("s1").expect("s1 状态保留");
        assert_eq!(state_after_rollback.incarnation, "inc-s1");
        assert_eq!(state_after_rollback.generation, 3);

        let mut reenabled = rolled_back.clone();
        reenabled.quality.queue_enabled = true;
        let effects = fixture.apply(&rolled_back, &mut reenabled, ConfigWriteMode::Edit, NOW + 1);

        assert!(effects.results.is_empty());
        assert!(fixture.task_store.all_pending().unwrap().is_empty());
        assert_eq!(
            fixture.all_ledger_rows(),
            expected,
            "重新启用后账本仍保留，供新鲜通过/测量条目复用"
        );
        let state_after_reenable = fixture.state("s1").expect("s1 状态保留");
        assert_eq!(state_after_reenable.incarnation, "inc-s1");
        assert_eq!(state_after_reenable.generation, 3);
        // 复用判定（通过类且未到期，按当前 interval）由 worker
        // `probe_task_reuses_fresh_ledger_without_probe` 与 schedule
        // `restart_reuses_fresh_ledger_without_reprobing_checked_candidates` 覆盖。
    }

    #[test]
    fn flush_pending_for_source_tx_applies_payload_and_returns_admitted() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let state = state_row("s1", "inc-s1", 4, &identity::plan_hash(&old, &old_s1));
        let fixture = Fixture::new();
        fixture.seed_state(&state);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "新组", 4)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        let mut config = old.clone();
        let results = fixture
            .tx(|tx| flush_pending_for_source_tx(tx, &mut config, "s1", NOW, false))
            .expect("flush 指定源");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "sync:s1:k1");
        assert_eq!(results[0].action, "admitted");
        assert_eq!(results[0].measured_at, NOW);
        assert!(!results[0].cached);
        assert_eq!(results[0].source_generation, 4);
        assert_eq!(results[0].next_check_at, NOW + 6 * 3_600);
        assert!(find_channel(&config, "s1", "k1").is_some());
        assert!(fixture.pending("s1").is_empty());
        assert!(fixture.all_ledger_rows().is_empty());
    }

    #[test]
    fn local_quality_rule_edit_affects_only_matching_source() {
        for scenario in ["source", "group", "channel"] {
            let old = base_config();
            let old_s1 = old.playlist.sources[0].clone();
            let old_s2 = old.playlist.sources[1].clone();
            let fixture = Fixture::new();
            let state_s1 = state_row("s1", "inc-s1", 1, &identity::plan_hash(&old, &old_s1));
            let state_s2 = state_row("s2", "inc-s2", 1, &identity::plan_hash(&old, &old_s2));
            fixture.seed_state(&state_s1);
            fixture.seed_state(&state_s2);
            fixture.seed_pending(
                "s1",
                &[pending_new(&state_s1, "k1", "http://up/k1.m3u8", "体育", 1)],
            );
            fixture.seed_pending(
                "s2",
                &[pending_new(&state_s2, "k2", "http://up/k2.m3u8", "新闻", 1)],
            );
            fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
            fixture.seed_ledger(&ledger_row("s2", "inc-s2", "fp-s2"));
            let before_s2_pending = fixture.pending("s2");

            let mut new = old.clone();
            let quality = QualityOverride {
                min_speed_mib: Some(4.0),
                ..QualityOverride::default()
            };
            match scenario {
                "source" => new.playlist.sources[0].quality = Some(quality),
                "group" => new.groups[0].quality = Some(quality),
                _ => new.groups[0].channels[0].quality = Some(quality),
            }

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            let s1 = fixture.state("s1").unwrap();
            assert_eq!(s1.generation, 2, "{scenario}: 受影响源代次加一");
            let pending_s1 = fixture.pending("s1");
            assert_eq!(pending_s1.len(), 1);
            assert_eq!(pending_s1[0].generation, 2);
            assert_eq!(pending_s1[0].attempts, 0);
            assert_eq!(pending_s1[0].state, PendingState::AwaitingRetry);
            assert_ne!(
                pending_s1[0].candidate_fingerprint, "old-fp-k1",
                "{scenario}: 指纹重算"
            );
            assert!(effects.cancelled_sources.contains(&"s1".to_string()));
            assert!(!effects.cancelled_sources.contains(&"s2".to_string()));

            let s2 = fixture.state("s2").unwrap();
            assert_eq!(s2.generation, 1, "{scenario}: 无关源不变");
            assert_eq!(fixture.pending("s2"), before_s2_pending);
            assert!(fixture.ledger("s1", "inc-s1", "fp-s1").is_some());
            assert!(fixture.ledger("s2", "inc-s2", "fp-s2").is_some());
        }
    }

    #[test]
    fn detached_source_clears_pending_and_ledger() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let fixture = Fixture::new();
        let state = state_row("s1", "inc-s1", 3, &identity::plan_hash(&old, &old_s1));
        fixture.seed_state(&state);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "体育", 3)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        let mut new = old.clone();
        let detached = subscription::detach_source(&mut new, "s1");
        assert_eq!(detached, 1);
        assert_eq!(new.playlist.sources.len(), old.playlist.sources.len());

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        let after = fixture.state("s1").expect("状态保留");
        assert_eq!(after.generation, 4);
        assert_eq!(after.incarnation, "inc-s1");
        assert!(fixture.pending("s1").is_empty());
        assert!(fixture.all_ledger_rows().is_empty());
        assert!(effects.cancelled_sources.contains(&"s1".to_string()));
    }

    #[test]
    fn flush_pending_for_source_tx_uses_probe_readiness_in_rule_hash() {
        let mut old = base_config();
        old.quality.ffprobe = true;
        let old_s1 = old.playlist.sources[0].clone();
        let state = state_row("s1", "inc-s1", 4, &identity::plan_hash(&old, &old_s1));
        let fixture = Fixture::new();
        fixture.seed_state(&state);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "新组", 4)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        let mut config = old.clone();

        let results = fixture
            .tx(|tx| flush_pending_for_source_tx(tx, &mut config, "s1", NOW, true))
            .expect("flush 指定源");
        assert_eq!(results.len(), 1);
        let group = config
            .groups
            .iter()
            .find(|group| {
                group
                    .channels
                    .iter()
                    .any(|channel| channel.source_id == "s1" && channel.source_key == "k1")
            })
            .expect("flush 目标分组");
        let channel = group
            .channels
            .iter()
            .find(|channel| channel.source_id == "s1" && channel.source_key == "k1")
            .expect("flush 频道");
        let rules = effective_rules(&config, group, channel);
        let ready_hash = rule_hash(&rules, &ProbeSignature::from_config(&config, true));
        let stale_hash = rule_hash(&rules, &ProbeSignature::from_config(&config, false));
        assert_ne!(ready_hash, stale_hash, "ffprobe 就绪状态必须进入规则哈希");
        assert_eq!(results[0].rule_hash, ready_hash, "flush 使用实际就绪状态");
    }

    #[test]
    fn flush_exported_helper_cleans_migrated_result_keys() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let state = state_row("s1", "inc-s1", 4, &identity::plan_hash(&old, &old_s1));
        let fixture = Fixture::new();
        fixture.seed_state(&state);
        fixture.seed_pending(
            "s1",
            &[pending_url_change(
                &state,
                "g1",
                "c1",
                "oldkey",
                "http://up/old.m3u8",
                "newkey",
                "http://up/new.m3u8",
                "体育",
                4,
            )],
        );
        fixture.seed_result(&admitted_result("sync:s1:oldkey"));
        let mut config = old.clone();
        let results = fixture
            .tx(|tx| flush_pending_for_source_tx(tx, &mut config, "s1", NOW, false))
            .expect("flush URL 变化");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "sync:s1:newkey");
        assert!(fixture.results.get("sync:s1:oldkey").unwrap().is_none());
    }

    #[test]
    fn malformed_or_unsupported_pending_does_not_block_config_write() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let state = state_row("s1", "inc-s1", 3, &identity::plan_hash(&old, &old_s1));
        let fixture = Fixture::new();
        fixture.seed_state(&state);
        let valid = pending_new(&state, "k1", "http://up/k1.m3u8", "新组", 3);
        let mut malformed = pending_new(&state, "k2", "http://up/k2.m3u8", "坏组", 3);
        malformed.payload = "{bad json".into();
        let mut unsupported = pending_new(&state, "k3", "http://up/k3.m3u8", "旧版组", 3);
        unsupported.payload_version = PENDING_PAYLOAD_VERSION + 1;
        fixture.seed_pending("s1", &[valid, malformed, unsupported]);
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));

        let mut new = old.clone();
        new.quality.enabled = false;
        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        assert_eq!(effects.results.len(), 1, "仅有效候选写入结果");
        assert_eq!(effects.results[0].key, "sync:s1:k1");
        assert!(channel_keys(&new, "s1").contains(&"k1".to_string()));
        assert!(!channel_keys(&new, "s1").contains(&"k2".to_string()));
        assert!(!channel_keys(&new, "s1").contains(&"k3".to_string()));
        assert!(fixture.task_store.all_pending().unwrap().is_empty());
        assert!(fixture.all_ledger_rows().is_empty());
        assert_eq!(
            fixture.state("s1").unwrap().resync_due,
            NOW,
            "坏行或旧版本行标记重新同步"
        );
    }

    #[test]
    fn planning_changes_cover_channel_edits_and_source_filters() {
        for scenario in [
            "channel_url",
            "channel_delete",
            "channel_move",
            "sync_follow",
            "include",
            "exclude",
            "name_rules",
            "playlist_name_rules",
        ] {
            let mut old = base_config();
            if scenario == "channel_move" {
                old.groups.push(sync_group("g2", "s1", "资讯", Vec::new()));
            }
            let old_s1 = old.playlist.sources[0].clone();
            let old_plan = identity::plan_hash(&old, &old_s1);
            let state = state_row("s1", "inc-s1", 3, &old_plan);
            let fixture = Fixture::new();
            fixture.seed_state(&state);
            fixture.seed_pending(
                "s1",
                &[pending_new(&state, "k1", "http://up/k1.m3u8", "体育", 3)],
            );
            fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
            let mut new = old.clone();
            match scenario {
                "channel_url" => {
                    new.groups[0].channels[0].url = "http://up/changed.m3u8".into();
                }
                "channel_delete" => {
                    new.groups[0].channels.clear();
                }
                "channel_move" => {
                    let moved = new.groups[0].channels.remove(0);
                    new.groups[1].channels.push(moved);
                }
                "sync_follow" => {
                    new.groups[0].channels[0].sync_follow = false;
                }
                "include" => {
                    new.playlist.sources[0].include.push("体育".into());
                }
                "exclude" => {
                    new.playlist.sources[0].exclude.push("广告".into());
                }
                "name_rules" => {
                    new.playlist.sources[0]
                        .name_rules
                        .push(NameRule::single("contains", "HD", "高清"));
                }
                _ => {
                    new.playlist
                        .name_rules
                        .push(NameRule::single("contains", "CCTV", "央视"));
                }
            }

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

            let after = fixture.state("s1").expect("s1 状态");
            assert_eq!(after.generation, 4, "{scenario}: 规划变化代次加一");
            assert_eq!(after.resync_due, NOW, "{scenario}: 触发重新同步");
            assert_eq!(
                after.plan_hash,
                identity::plan_hash(&new, &new.playlist.sources[0]),
                "{scenario}: plan_hash 更新"
            );
            assert!(fixture.pending("s1").is_empty(), "{scenario}: pending 删除");
            assert!(
                fixture.ledger("s1", "inc-s1", "fp-s1").is_some(),
                "{scenario}: 账本保留"
            );
            assert!(effects.cancelled_sources.contains(&"s1".to_string()));
            assert!(effects.results.is_empty());
        }
    }

    #[test]
    fn source_scoped_plan_hash_keeps_other_source_pending_valid() {
        let mut old = base_config();
        old.groups.push(sync_group(
            "g2",
            "s2",
            "新闻",
            vec![sync_channel(
                "s2",
                "c2",
                "k2",
                "http://up/2.m3u8",
                "频道2",
                "新闻",
            )],
        ));
        let old_s1 = old.playlist.sources[0].clone();
        let old_s2 = old.playlist.sources[1].clone();
        let plan_s1 = identity::plan_hash(&old, &old_s1);
        let plan_s2 = identity::plan_hash(&old, &old_s2);
        let state_s1 = state_row("s1", "inc-s1", 3, &plan_s1);
        let state_s2 = state_row("s2", "inc-s2", 3, &plan_s2);
        let fixture = Fixture::new();
        fixture.seed_state(&state_s1);
        fixture.seed_state(&state_s2);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state_s1, "k1", "http://up/k1.m3u8", "体育", 3)],
        );
        fixture.seed_pending(
            "s2",
            &[pending_new(&state_s2, "k3", "http://up/k3.m3u8", "新闻", 3)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        fixture.seed_ledger(&ledger_row("s2", "inc-s2", "fp-s2"));

        let mut new = old.clone();
        new.groups
            .iter_mut()
            .find(|group| group.id == "g2")
            .unwrap()
            .channels[0]
            .url = "http://up/2-new.m3u8".into();
        let new_s1 = new.playlist.sources[0].clone();

        assert_eq!(
            identity::plan_hash(&new, &new_s1),
            plan_s1,
            "其他源频道编辑不改变本源 plan_hash"
        );
        assert_ne!(identity::plan_hash(&new, &new.playlist.sources[1]), plan_s2);

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        assert_eq!(fixture.state("s1").unwrap(), state_s1, "s1 状态不变");
        let pending_s1 = fixture.pending("s1");
        assert_eq!(pending_s1.len(), 1, "s1 pending 保留");
        assert_eq!(pending_s1[0].plan_hash, plan_s1);
        assert!(!effects.cancelled_sources.contains(&"s1".to_string()));
        assert!(fixture.ledger("s1", "inc-s1", "fp-s1").is_some());

        let s2 = fixture.state("s2").unwrap();
        assert_eq!(s2.generation, 4, "s2 规划变化代次加一");
        assert_eq!(s2.resync_due, NOW);
        assert!(fixture.pending("s2").is_empty());
        assert!(effects.cancelled_sources.contains(&"s2".to_string()));
        assert!(fixture.ledger("s2", "inc-s2", "fp-s2").is_some());

        let work = worker::build_admission_work(&new, &new_s1, &pending_s1, None, false)
            .expect("构造准入工作项");
        match work {
            AdmissionWork::Items(items) => assert_eq!(items.len(), 1),
            AdmissionWork::NeedsResync => panic!("无关源编辑不应导致 NeedsResync"),
        }
    }

    #[test]
    fn identical_edit_is_noop() {
        let old = base_config();
        let old_s1 = old.playlist.sources[0].clone();
        let state = state_row("s1", "inc-s1", 3, &identity::plan_hash(&old, &old_s1));
        let fixture = Fixture::new();
        fixture.seed_state(&state);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state, "k1", "http://up/k1.m3u8", "体育", 3)],
        );
        fixture.seed_ledger(&ledger_row("s1", "inc-s1", "fp-s1"));
        let before_pending = fixture.pending("s1");
        let mut new = old.clone();

        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        assert!(is_clean_effects(&effects));
        assert_eq!(fixture.state("s1").unwrap(), state);
        assert_eq!(fixture.pending("s1"), before_pending);
        assert!(fixture.ledger("s1", "inc-s1", "fp-s1").is_some());
    }

    #[tokio::test]
    async fn disabling_cache_or_zero_ttl_clears_entries_and_bumps_epoch() {
        for scenario in ["disable_cache", "zero_ttl"] {
            let mut old = base_config();
            old.quality.probe_cache_enabled = true;
            old.quality.probe_cache_ttl_secs = 120;
            old.quality.probe_cache_max_entries = 2048;
            let fixture = Fixture::new();
            assert!(!fixture.cache.configure(true, 120, 2048));
            let key = channel_cache_key(&old, "s1", "g1", "c1").expect("构造缓存 key");
            let now = Instant::now();
            assert!(fixture
                .cache
                .put(key.clone(), cached_probe(), now, fixture.cache.epoch()));
            let before = fixture.cache.epoch();

            let mut new = old.clone();
            match scenario {
                "disable_cache" => new.quality.probe_cache_enabled = false,
                _ => new.quality.probe_cache_ttl_secs = 0,
            }
            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);
            assert!(effects.cache_epoch_bump, "{scenario}: 需递增缓存代次");
            assert_eq!(fixture.cache.stats().entries, 0, "{scenario}: 清空条目");
            assert_eq!(
                fixture.cache.epoch(),
                before + 1,
                "{scenario}: epoch 递增一次"
            );
            assert!(
                matches!(
                    fixture.cache.get(&key, now, fixture.cache.epoch()),
                    CacheLookup::Miss
                ),
                "{scenario}: 旧条目已清除"
            );

            let mut restored = new.clone();
            restored.quality.probe_cache_enabled = true;
            restored.quality.probe_cache_ttl_secs = 120;
            let effects = fixture.apply(&new, &mut restored, ConfigWriteMode::Edit, NOW + 1);
            assert!(
                !effects.cache_epoch_bump,
                "{scenario}: 重新开启不递增 epoch"
            );
            assert_eq!(fixture.cache.epoch(), before + 1);
            assert_eq!(fixture.cache.stats().entries, 0);
            assert!(
                matches!(
                    fixture.cache.get(&key, now, fixture.cache.epoch()),
                    CacheLookup::Miss
                ),
                "{scenario}: 重新开启后旧条目不存在"
            );
        }
    }

    #[tokio::test]
    async fn quality_off_or_queue_rollback_clears_cache_and_bumps_epoch() {
        for scenario in ["quality_off", "queue_rollback"] {
            let mut old = base_config();
            old.quality.enabled = true;
            old.quality.queue_enabled = true;
            old.quality.probe_cache_enabled = true;
            old.quality.probe_cache_ttl_secs = 120;
            let fixture = Fixture::new();
            assert!(!fixture.cache.configure(true, 120, 2048));
            let key = channel_cache_key(&old, "s1", "g1", "c1").expect("构造缓存 key");
            let now = Instant::now();
            assert!(fixture
                .cache
                .put(key.clone(), cached_probe(), now, fixture.cache.epoch()));
            let before = fixture.cache.epoch();

            let mut new = old.clone();
            match scenario {
                "quality_off" => new.quality.enabled = false,
                _ => new.quality.queue_enabled = false,
            }
            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);
            assert!(effects.cache_epoch_bump, "{scenario}: 需递增缓存代次");
            assert_eq!(fixture.cache.stats().entries, 0, "{scenario}: 清空条目");
            assert_eq!(
                fixture.cache.epoch(),
                before + 1,
                "{scenario}: epoch 递增一次"
            );
            assert!(
                matches!(
                    fixture.cache.get(&key, now, fixture.cache.epoch()),
                    CacheLookup::Miss
                ),
                "{scenario}: 旧条目已清除"
            );
        }
    }

    #[tokio::test]
    async fn shrinking_max_entries_trims_cache_immediately() {
        let mut old = base_config();
        old.quality.probe_cache_enabled = true;
        old.quality.probe_cache_ttl_secs = 120;
        old.quality.probe_cache_max_entries = 4;
        let fixture = Fixture::new();
        assert!(!fixture.cache.configure(true, 120, 4));
        let now = Instant::now();
        for n in 0..3 {
            assert!(fixture
                .cache
                .put(cache_key_n(n), cached_probe(), now, fixture.cache.epoch()));
        }
        let epoch = fixture.cache.epoch();

        let mut new = old.clone();
        new.quality.probe_cache_max_entries = 2;
        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);
        assert!(!effects.cache_epoch_bump, "容量变化不递增 epoch");
        assert_eq!(fixture.cache.epoch(), epoch);
        assert_eq!(fixture.cache.stats().entries, 2, "立即裁剪到新上限");
        assert_eq!(fixture.cache.stats().evicted, 1, "裁剪计入驱逐");
    }

    #[tokio::test]
    async fn timeout_and_rule_edits_do_not_clear_cache_but_change_keys() {
        for scenario in ["timeout", "rule"] {
            let mut old = base_config();
            old.quality.probe_cache_enabled = true;
            old.quality.probe_cache_ttl_secs = 120;
            if scenario == "rule" {
                old.quality.rules.min_speed_mib = 0.0;
            }
            let fixture = Fixture::new();
            assert!(!fixture.cache.configure(true, 120, 2048));
            let old_key = channel_cache_key(&old, "s1", "g1", "c1").expect("旧 key");
            let now = Instant::now();
            assert!(fixture
                .cache
                .put(old_key.clone(), cached_probe(), now, fixture.cache.epoch()));
            let epoch = fixture.cache.epoch();

            let mut new = old.clone();
            match scenario {
                "timeout" => new.quality.timeout_secs += 5,
                _ => new.quality.rules.min_speed_mib = 2.5,
            }
            let new_key = channel_cache_key(&new, "s1", "g1", "c1").expect("新 key");
            assert_ne!(old_key, new_key, "{scenario}: 探测 key 改变");

            let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);
            assert!(!effects.cache_epoch_bump, "{scenario}: 不清空缓存");
            assert_eq!(fixture.cache.stats().entries, 1, "{scenario}: 条目保留");
            assert_eq!(fixture.cache.epoch(), epoch);
            assert!(
                matches!(
                    fixture.cache.get(&old_key, now, fixture.cache.epoch()),
                    CacheLookup::Hit(_)
                ),
                "{scenario}: 旧条目仍在缓存"
            );
            assert!(
                matches!(
                    fixture.cache.get(&new_key, now, fixture.cache.epoch()),
                    CacheLookup::Miss
                ),
                "{scenario}: 新 key 不命中旧条目"
            );
        }
    }

    #[tokio::test]
    async fn deleting_a_source_does_not_clear_unrelated_cache_entries() {
        let mut old = base_config();
        old.groups.push(sync_group(
            "g2",
            "s2",
            "新闻",
            vec![sync_channel(
                "s2",
                "c2",
                "k2",
                "http://up/k2.m3u8",
                "频道2",
                "新闻",
            )],
        ));
        old.quality.probe_cache_enabled = true;
        old.quality.probe_cache_ttl_secs = 120;
        let old_s1 = old.playlist.sources[0].clone();
        let state_s1 = state_row("s1", "inc-s1", 1, &identity::plan_hash(&old, &old_s1));
        let fixture = Fixture::new();
        fixture.seed_state(&state_s1);
        fixture.seed_pending(
            "s1",
            &[pending_new(&state_s1, "p1", "http://up/p1.m3u8", "体育", 1)],
        );
        let pending_row = fixture
            .pending("s1")
            .into_iter()
            .next()
            .expect("pending 行");
        assert!(!fixture.cache.configure(true, 120, 2048));
        let key_a = channel_cache_key(&old, "s1", "g1", "c1").expect("A 频道 key");
        let key_pending_a = pending_cache_key(&old, "s1", &pending_row).expect("A pending key");
        let key_b = channel_cache_key(&old, "s2", "g2", "c2").expect("B 频道 key");
        let now = Instant::now();
        let epoch = fixture.cache.epoch();
        for key in [&key_a, &key_pending_a, &key_b] {
            assert!(fixture
                .cache
                .put(key.clone(), cached_probe(), now, fixture.cache.epoch()));
        }

        let mut new = old.clone();
        new.playlist.sources.retain(|source| source.id != "s1");
        let effects = fixture.apply(&old, &mut new, ConfigWriteMode::Edit, NOW);

        assert!(!effects.cache_epoch_bump, "删除源不整体递增 epoch");
        assert_eq!(fixture.cache.epoch(), epoch, "不整体清空缓存");
        assert_eq!(fixture.cache.stats().entries, 1, "仅保留无关源条目");
        assert!(
            matches!(
                fixture.cache.get(&key_b, now, fixture.cache.epoch()),
                CacheLookup::Hit(_)
            ),
            "无关源 B 条目保留"
        );
        assert!(
            matches!(
                fixture.cache.get(&key_a, now, fixture.cache.epoch()),
                CacheLookup::Miss
            ),
            "源 A 频道 key 被移除"
        );
        assert!(
            matches!(
                fixture
                    .cache
                    .get(&key_pending_a, now, fixture.cache.epoch()),
                CacheLookup::Miss
            ),
            "源 A pending key 被移除"
        );
    }
}
