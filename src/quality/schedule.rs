//! 质量校验调度：周期、预算与手动入口。

use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use crate::{
    config::model::{Channel, Config, Group},
    state::AppState,
};

use super::{
    admission::ProbeSignature,
    commit::materialized_fingerprint,
    engine::{due_targets, RunTrigger},
    identity::{self, PendingKind, PENDING_PAYLOAD_VERSION},
    probe::{ProbeLimits, ProbeMode},
    queue::{CancelFlag, ParentKind, ParentRun, ParentState, SlotKey, TaskTrigger},
    rules::EffectiveRules,
    state::{RunError, RunMode, RunScope},
    task_store::{PendingPayload, PendingRow, TaskStore},
    worker::{self, WorkItem, WorkItemClass},
};

/// 单轮可处理的频道数。
pub fn run_limit(budget_mb: u64, per_channel_mb: f64, max_channels: u64) -> usize {
    let by_count = if max_channels == 0 {
        usize::MAX
    } else {
        usize::try_from(max_channels).unwrap_or(usize::MAX)
    };
    if budget_mb == 0 || per_channel_mb <= 0.0 {
        return by_count;
    }
    let by_budget = (budget_mb as f64 / per_channel_mb).floor() as usize;
    // 预算小于单频道估算时仍跑一个。否则设置一个合法预算会让功能静默失效。
    by_budget.max(1).min(by_count)
}

/// 队列路径检查周期与扫描待决行的间隔。
pub const PENDING_SCAN_INTERVAL_SECS: u64 = 30;

fn scope_matches_channel(scope: &RunScope, group: &Group, channel: &Channel) -> bool {
    match scope {
        RunScope::All => true,
        RunScope::Source(id) => &channel.source_id == id,
        RunScope::Group(id) => &group.id == id,
        RunScope::Channel(gid, cid) => &group.id == gid && &channel.id == cid,
    }
}

fn pending_payload(row: &PendingRow) -> Option<PendingPayload> {
    serde_json::from_str::<PendingPayload>(&row.payload).ok()
}

fn pending_row_in_scope(
    config: &Config,
    scope: &RunScope,
    row: &PendingRow,
    payload: Option<&PendingPayload>,
) -> bool {
    match scope {
        RunScope::All => true,
        RunScope::Source(id) => &row.source_id == id,
        RunScope::Group(gid) => {
            let Some(payload) = payload else {
                return false;
            };
            if &payload.group.merge_id == gid {
                return true;
            }
            let Some(source) = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == row.source_id)
            else {
                return false;
            };
            crate::subscription::find_target_group(&config.groups, source, &payload.group)
                .is_some_and(|index| &config.groups[index].id == gid)
        }
        RunScope::Channel(gid, cid) => &row.existing_gid == gid && &row.existing_cid == cid,
    }
}

fn pending_row_active(config: &Config, row: &PendingRow, payload: Option<&PendingPayload>) -> bool {
    let Some(payload) = payload else {
        return false;
    };
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == row.source_id)
    else {
        return false;
    };
    if row.kind == PendingKind::UrlChange {
        if let Some((group, channel)) = identity::locate_existing_channel(config, source, row) {
            if crate::quality::exempt::channel(config, group, channel).is_some() {
                return false;
            }
        }
    }
    let target = identity::pending_target_group(config, source, &payload.group);
    crate::quality::exempt::candidate(
        source,
        target,
        &payload.channel.source_group,
        &payload.channel.rule_key,
        &payload.channel.url,
    )
    .is_none()
}

/// 判断范围是否指向配置或待决行中存在对象。
pub fn scope_exists(config: &Config, pending: &TaskStore, scope: &RunScope) -> bool {
    let pending_rows = pending.all_pending().unwrap_or_default();
    match scope {
        RunScope::All => {
            config.playlist.sources.iter().any(|source| source.enabled)
                || config
                    .groups
                    .iter()
                    .filter(|group| group.access != "archived")
                    .flat_map(|group| group.channels.iter())
                    .any(|channel| channel.source_id.is_empty())
        }
        RunScope::Source(id) => config
            .playlist
            .sources
            .iter()
            .any(|source| &source.id == id),
        RunScope::Group(id) => {
            config.group(id).is_some()
                || pending_rows.iter().any(|row| {
                    let payload = pending_payload(row);
                    pending_row_in_scope(config, scope, row, payload.as_ref())
                })
        }
        RunScope::Channel(gid, cid) => {
            config
                .group(gid)
                .is_some_and(|group| group.channels.iter().any(|channel| &channel.id == cid))
                || pending_rows
                    .iter()
                    .any(|row| pending_row_in_scope(config, scope, row, None))
        }
    }
}

/// 范围内是否还有参与质量检测的对象。全免检时不启动空运行。
pub fn scope_has_active(config: &Config, pending: &TaskStore, scope: &RunScope) -> bool {
    if config
        .groups
        .iter()
        .filter(|group| group.access != "archived")
        .flat_map(|group| group.channels.iter().map(move |channel| (group, channel)))
        .filter(|(group, channel)| scope_matches_channel(scope, group, channel))
        .any(|(group, channel)| crate::quality::exempt::channel(config, group, channel).is_none())
    {
        return true;
    }
    pending.all_pending().unwrap_or_default().iter().any(|row| {
        let payload = pending_payload(row);
        pending_row_in_scope(config, scope, row, payload.as_ref())
            && pending_row_active(config, row, payload.as_ref())
    })
}

pub(crate) fn probe_mode(value: &str) -> ProbeMode {
    match value {
        "playlist" => ProbeMode::Playlist,
        "speed" => ProbeMode::Speed,
        "full" => ProbeMode::Full,
        _ => ProbeMode::Reachability,
    }
}

fn probe_rank(mode: ProbeMode) -> u8 {
    match mode {
        ProbeMode::Reachability => 0,
        ProbeMode::Playlist => 1,
        ProbeMode::Speed => 2,
        ProbeMode::Full => 3,
    }
}

fn mode_at_least(configured: ProbeMode, required: ProbeMode) -> ProbeMode {
    if probe_rank(required) > probe_rank(configured) {
        required
    } else {
        configured
    }
}

/// 规则需要更深的探测数据时自动提升档位。
///
/// 设计见 `docs/design/13-availability-and-speedtest.md` §5.5：
/// 速率规则至少 `speed`，分辨率与广告规则至少 `playlist`。
pub(crate) fn required_probe_mode(config: &Config, rules: &EffectiveRules) -> ProbeMode {
    let mut mode = probe_mode(&config.quality.probe_mode);
    if rules.min_resolution_px.is_some() || rules.max_resolution_px.is_some() {
        mode = mode_at_least(mode, ProbeMode::Playlist);
    }
    if rules.min_speed_mib > 0.0
        || rules
            .resolution_speed_map
            .values()
            .any(|speed| *speed > 0.0)
    {
        mode = mode_at_least(mode, ProbeMode::Speed);
    }
    if rules.fallback_speed_mib > 0.0 {
        mode = mode_at_least(mode, ProbeMode::Speed);
    }
    mode
}

pub(crate) fn probe_limits(
    config: &Config,
    ffprobe_path: PathBuf,
    ffprobe_ready: bool,
) -> ProbeLimits {
    ProbeLimits {
        timeout: Duration::from_secs(config.quality.timeout_secs.max(1)),
        speed_timeout: Duration::from_secs(config.quality.speed_timeout_secs.max(1)),
        max_playlist_bytes: (config.quality.max_playlist_kb as usize).saturating_mul(1024),
        max_sample_bytes: config.quality.sample_bytes_kb.saturating_mul(1024),
        max_sample_secs: config.quality.sample_secs,
        sample_segments: config.quality.sample_segments as usize,
        ffprobe: config.quality.ffprobe,
        ffprobe_ready,
        ffprobe_path,
        ffprobe_timeout: Duration::from_secs(config.quality.ffprobe_timeout_secs),
        ffprobe_sample_bytes: (config.quality.ffprobe_sample_kb as usize).saturating_mul(1024),
        ffprobe_min_speed_mib: config.quality.ffprobe_min_speed_mib,
    }
}

/// 全局关闭时手动校验只测量。
pub fn measure_only_for(config: &Config) -> bool {
    !config.quality.enabled
}

/// 手动检测入队失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualRunError {
    QueueDisabled,
    Disabled,
    InvalidScope,
    ScopeMissing,
    NoActive,
}

/// 手动检测入队结果。
#[derive(Debug, Clone)]
pub struct ManualEnqueue {
    pub run_id: String,
    pub parent_run_id: String,
    /// 前方等待的父运行数；0 表示无更早排队。
    pub queued: usize,
    /// 手动等待队列 1-based 名次；立即活动为 0。
    pub position: usize,
    pub measure_only: bool,
    pub bypass_cache: bool,
}

fn scope_shape_valid(scope: &RunScope) -> bool {
    match scope {
        RunScope::All => true,
        RunScope::Source(id) | RunScope::Group(id) => !id.trim().is_empty(),
        RunScope::Channel(gid, cid) => !gid.trim().is_empty() && !cid.trim().is_empty(),
    }
}

/// 将一次手动检测请求注册为父运行。
pub fn enqueue_manual_run(
    state: &Arc<AppState>,
    scope: RunScope,
    bypass_cache: bool,
) -> Result<ManualEnqueue, ManualRunError> {
    let config = state.snapshot();
    if !config.quality.queue_enabled {
        return Err(ManualRunError::QueueDisabled);
    }
    if !scope_shape_valid(&scope) {
        return Err(ManualRunError::InvalidScope);
    }
    let measure_only = !config.quality.enabled;
    if !measure_only {
        if !scope_exists(&config, &state.task_store, &scope) {
            return Err(ManualRunError::ScopeMissing);
        }
        if !scope_has_active(&config, &state.task_store, &scope) {
            return Err(ManualRunError::NoActive);
        }
    }
    let now = crate::schedule::now_epoch();
    let work = build_detect_work(
        state,
        &config,
        &scope,
        TaskTrigger::Manual,
        true,
        measure_only,
        now,
    )
    .map_err(|error| {
        tracing::warn!(%error, "构造手动检测工作失败");
        ManualRunError::NoActive
    })?;
    let child_slots: Vec<SlotKey> = work.into_iter().map(|(slot, _)| slot).collect();
    if child_slots.is_empty() {
        return Err(ManualRunError::NoActive);
    }
    let run_id = format!("q-{}", uuid::Uuid::new_v4());
    let parent = ParentRun {
        run_id: run_id.clone(),
        trigger: RunTrigger::Manual,
        scope,
        kind: ParentKind::Manual,
        state: ParentState::Queued,
        cancel: CancelFlag::new(),
        created_at: now,
        started_at: None,
        finished_at: None,
        children: BTreeMap::new(),
        stats: super::queue::TaskStats::default(),
        bypass_cache,
        include_not_due: true,
        measure_only,
    };
    let _ = state
        .quality_queue
        .register_parent(parent, child_slots, now);
    let snapshot = state.quality_queue.parent_snapshot(&run_id, now);
    let position = snapshot
        .as_ref()
        .map_or(0, |snapshot| snapshot.queue_position);
    let queued = if snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.state == ParentState::Queued)
    {
        position.saturating_sub(1)
    } else {
        0
    };
    Ok(ManualEnqueue {
        run_id: run_id.clone(),
        parent_run_id: run_id,
        queued,
        position,
        measure_only,
        bypass_cache,
    })
}

/// 构造检测工作项，按槽分组。
#[allow(clippy::too_many_arguments)]
pub fn build_detect_work(
    state: &Arc<AppState>,
    config: &Config,
    scope: &RunScope,
    trigger: TaskTrigger,
    include_not_due: bool,
    measure_only: bool,
    now: i64,
) -> anyhow::Result<Vec<(SlotKey, Vec<WorkItem>)>> {
    let ffprobe_ready = if config.quality.ffprobe {
        state
            .ffprobe_ready
            .try_read()
            .ok()
            .and_then(|guard| *guard)
            .unwrap_or(false)
    } else {
        false
    };
    let probe = ProbeSignature::from_config(config, ffprobe_ready);
    let include_not_due = include_not_due || trigger == TaskTrigger::Manual;

    let mut slots: BTreeMap<SlotKey, Vec<WorkItem>> = BTreeMap::new();
    for group in &config.groups {
        if group.access == "archived" {
            continue;
        }
        for channel in &group.channels {
            if !scope_matches_channel(scope, group, channel) {
                continue;
            }
            if channel.source_id.is_empty() {
                if crate::quality::exempt::channel(config, group, channel).is_none() {
                    slots
                        .entry(SlotKey::ManualChannel {
                            gid: group.id.clone(),
                            cid: channel.id.clone(),
                        })
                        .or_default();
                }
            } else if let Some(source) = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == channel.source_id)
            {
                if source.enabled && source.mode == "sync" {
                    slots.entry(SlotKey::Source(source.id.clone())).or_default();
                }
            }
        }
    }

    let due = due_targets(
        config,
        &state.quality_store,
        &state.task_store,
        scope,
        now,
        0,
        measure_only,
        include_not_due,
        &probe,
    )?;
    for candidate in due.items {
        if candidate.scope == super::admission::CandidateScope::Manual {
            if candidate.source_id.is_empty() {
                let slot = SlotKey::ManualChannel {
                    gid: candidate.gid.clone(),
                    cid: candidate.cid.clone(),
                };
                slots.entry(slot.clone()).or_default().push(WorkItem {
                    candidate,
                    pending_id: None,
                    payload: None,
                    identity_key: String::new(),
                    candidate_fingerprint: None,
                    class: WorkItemClass::ManualChannel,
                });
            }
            continue;
        }
        let Some(source) = config.playlist.sources.iter().find(|source| {
            source.id == candidate.source_id && source.enabled && source.mode == "sync"
        }) else {
            continue;
        };
        if let Some(previous) = state.quality_store.get(&candidate.key)? {
            if matches!(previous.action.as_str(), "held" | "removal_paused")
                && !matches!(scope, RunScope::All)
                && previous.guard_scope == "all"
            {
                continue;
            }
        }
        let Some(state_row) = state.task_store.source_state(&candidate.source_id)? else {
            continue;
        };
        let fingerprint =
            materialized_fingerprint(config, source, &state_row, &candidate, ffprobe_ready);
        let identity_key = candidate.source_key.clone();
        slots
            .entry(SlotKey::Source(candidate.source_id.clone()))
            .or_default()
            .push(WorkItem {
                candidate,
                pending_id: None,
                payload: None,
                identity_key,
                candidate_fingerprint: Some(fingerprint),
                class: WorkItemClass::Materialized,
            });
    }

    let pending_rows = state.task_store.all_pending()?;
    for row in pending_rows {
        if row.payload_version != PENDING_PAYLOAD_VERSION {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<PendingPayload>(&row.payload) else {
            continue;
        };
        if !pending_row_in_scope(config, scope, &row, Some(&payload)) {
            continue;
        }
        let Some(source) =
            config.playlist.sources.iter().find(|source| {
                source.id == row.source_id && source.enabled && source.mode == "sync"
            })
        else {
            continue;
        };
        let slot = SlotKey::Source(row.source_id.clone());
        slots.entry(slot.clone()).or_default();
        if !include_not_due && row.next_due > now {
            continue;
        }
        if let Some(item) =
            worker::work_item_from_payload(config, source, &row, payload, ffprobe_ready)?
        {
            slots.entry(slot).or_default().push(item);
        }
    }

    Ok(slots.into_iter().collect())
}

/// 下一次计划运行时间。关闭或配置非法时返回 `None`。
pub fn next_run_at(config: &Config, last_run: i64, now: i64) -> Option<i64> {
    if !config.quality.enabled {
        return None;
    }
    match config.quality.schedule.as_str() {
        "cron" => crate::cron::cron_preview(
            &config.quality.cron,
            now,
            config.server.timezone_offset_hours as i64,
            1,
        )
        .ok()
        .and_then(|times| times.first().copied()),
        "interval" => {
            if last_run <= 0 {
                return Some(now.saturating_add(60));
            }
            Some(
                last_run.saturating_add(
                    i64::try_from(config.quality.interval_hours)
                        .unwrap_or(i64::MAX / 3_600)
                        .saturating_mul(3_600),
                ),
            )
        }
        _ => None,
    }
}

/// 周期任务是否到期。`last_run` 为上次完成时间。
fn schedule_due(config: &Config, last_run: i64, now: i64) -> bool {
    match config.quality.schedule.as_str() {
        "cron" => crate::cron::cron_due(
            &config.quality.cron,
            now,
            config.server.timezone_offset_hours as i64,
            last_run,
        ),
        "interval" => next_run_at(config, last_run, now).is_some_and(|next| now >= next),
        _ => false,
    }
}

/// 队列路径的周期检测是否到期。质量关闭或回滚时由旧引擎处理。
pub fn check_periodic_due(state: &Arc<AppState>, now: i64) -> bool {
    let config = state.snapshot();
    if !config.quality.enabled || !config.quality.queue_enabled {
        return false;
    }
    if next_run_at(&config, 0, now).is_none() {
        return false;
    }
    let last_run = state
        .quality_store
        .meta_get("last_run_at")
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if last_run <= 0 {
        return true;
    }
    schedule_due(&config, last_run, now)
}

/// 将周期全量检测注册为 All 父运行。已有活动周期父运行时跳过。
pub fn enqueue_periodic_all(state: &Arc<AppState>, now: i64) -> Option<String> {
    let config = state.snapshot();
    if !config.quality.enabled || !config.quality.queue_enabled {
        return None;
    }
    if !check_periodic_due(state, now) {
        return None;
    }
    if state.quality_queue.parent_runs(now).iter().any(|snapshot| {
        snapshot.kind == ParentKind::Periodic
            && matches!(
                snapshot.state,
                ParentState::Queued | ParentState::Active | ParentState::Paused
            )
    }) {
        return None;
    }
    let mut slots = BTreeMap::new();
    for source in &config.playlist.sources {
        if source.enabled && source.mode == "sync" {
            slots.insert(SlotKey::Source(source.id.clone()), ());
        }
    }
    for group in &config.groups {
        if group.access == "archived" {
            continue;
        }
        for channel in &group.channels {
            if channel.source_id.is_empty() {
                slots.insert(
                    SlotKey::ManualChannel {
                        gid: group.id.clone(),
                        cid: channel.id.clone(),
                    },
                    (),
                );
            }
        }
    }
    if slots.is_empty() {
        return None;
    }
    let child_slots: Vec<SlotKey> = slots.into_keys().collect();
    let run_id = format!("q-{}", uuid::Uuid::new_v4());
    let parent = ParentRun {
        run_id: run_id.clone(),
        trigger: RunTrigger::Schedule,
        scope: RunScope::All,
        kind: ParentKind::Periodic,
        state: ParentState::Queued,
        cancel: CancelFlag::new(),
        created_at: now,
        started_at: None,
        finished_at: None,
        children: BTreeMap::new(),
        stats: super::queue::TaskStats::default(),
        bypass_cache: false,
        include_not_due: false,
        measure_only: false,
    };
    let _ = state
        .quality_queue
        .register_parent(parent, child_slots, now);
    Some(run_id)
}

/// 清理过期结果。
pub fn cleanup_quality_results(state: &AppState) -> anyhow::Result<usize> {
    let config = state.snapshot();
    state.quality_store.cleanup(
        config.quality.result_retention_days,
        crate::schedule::now_epoch(),
    )
}

/// 发起一次手动校验。全局关闭时只测量。
pub async fn run_now(
    state: Arc<AppState>,
    scope: RunScope,
    _mode: RunMode,
) -> Result<(String, usize), RunError> {
    let config = (*state.snapshot()).clone();
    if !scope_exists(&config, &state.task_store, &scope) {
        return Err(RunError::InvalidScope);
    }
    let run_id = format!("q-{}", uuid::Uuid::new_v4());
    let measure_only = measure_only_for(&config);
    if !state
        .quality
        .try_start_run(&run_id, "manual", 0, measure_only)
    {
        return Err(RunError::Busy);
    }
    let state_for_task = state.clone();
    let run_id_for_task = run_id.clone();
    let scope_for_task = scope.clone();
    tokio::spawn(async move {
        let spec = super::engine::RunSpec {
            run_id: run_id_for_task.clone(),
            trigger: super::engine::RunTrigger::Manual,
            scope: scope_for_task,
            measure_only,
        };
        if let Err(error) = super::engine::run(&state_for_task, spec).await {
            tracing::warn!(run_id = %run_id_for_task, %error, "质量校验失败");
            state_for_task.quality.update_run(|run| {
                run.error = Some(format!("{error:#}"));
                run.phase = "failed".into();
                run.finished = true;
            });
        }
    });
    Ok((run_id, 0))
}

/// 队列路径单轮检查：启动 worker 池，质量开启时触发周期入队。
fn queue_loop_tick(state: &Arc<AppState>, config: &Config, now: i64) {
    super::worker::spawn_quality_workers(state.clone());
    if config.quality.enabled {
        // Task 16: scan_due_pending
        if check_periodic_due(state, now) {
            let _ = enqueue_periodic_all(state, now);
        }
    }
}

/// 周期调度。启动后等待 60 秒，每 30 秒检查一次。
pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let startup_due_at = crate::schedule::now_epoch();
        let mut last_cleanup = 0i64;
        loop {
            let config = (*state.snapshot()).clone();
            let now = crate::schedule::now_epoch();
            if now.saturating_sub(last_cleanup) >= 86_400 {
                if let Err(error) = cleanup_quality_results(&state) {
                    tracing::warn!(%error, "清理质量结果失败");
                }
                last_cleanup = now;
            }
            if config.quality.queue_enabled {
                queue_loop_tick(&state, &config, now);
                tokio::time::sleep(Duration::from_secs(PENDING_SCAN_INTERVAL_SECS)).await;
                continue;
            }
            if !config.quality.enabled || next_run_at(&config, 0, now).is_none() {
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            let last_run = state
                .quality_store
                .meta_get("last_run_at")
                .ok()
                .flatten()
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            let due = if last_run <= 0 {
                now >= startup_due_at
            } else {
                schedule_due(&config, last_run, now)
            };
            if !due || state.quality.run_status().is_some_and(|run| !run.finished) {
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            let run_id = format!("q-{}", uuid::Uuid::new_v4());
            if !state.quality.try_start_run(&run_id, "schedule", 0, false) {
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            let spec = super::engine::RunSpec {
                run_id: run_id.clone(),
                trigger: super::engine::RunTrigger::Schedule,
                scope: RunScope::All,
                measure_only: false,
            };
            if let Err(error) = super::engine::run(&state, spec).await {
                tracing::warn!(%error, "周期质量校验失败");
                state.quality.update_run(|run| {
                    run.error = Some(format!("{error:#}"));
                    run.phase = "failed".into();
                    run.finished = true;
                });
            }
            let finished = crate::schedule::now_epoch();
            let _ = state
                .quality_store
                .meta_set("last_run_at", &finished.to_string());
            if let Some(next) = next_run_at(&(*state.snapshot()).clone(), finished, finished) {
                let _ = state
                    .quality_store
                    .meta_set("next_run_at", &next.to_string());
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

    use rusqlite::Transaction;

    use super::*;
    use crate::{
        config::model::{Channel, Group, PlaylistSource, QualityOverride},
        quality::{
            admission::{rule_hash, url_hash_hex, ProbeSignature},
            identity::{self, PendingKind, PENDING_PAYLOAD_VERSION},
            queue::{ParentKind, ParentState, SlotKey, TaskTrigger},
            rules::effective_rules,
            store::QualityResult,
            task_store::{
                GuardScope, NewPending, PendingPayload, PendingRow, PendingState, SourceState,
                TaskStore,
            },
            worker::WorkItemClass,
        },
        subscription::{PlannedChannel, PlannedGroup},
    };

    struct Fixture {
        state: Arc<AppState>,
        dir: PathBuf,
        now: i64,
    }

    impl Fixture {
        fn new(config: Config) -> Self {
            let dir = std::env::temp_dir().join(format!("tvb-schedule-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("建临时目录");
            let mut config = config;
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

        fn seed_source_state(
            &self,
            source_id: &str,
            incarnation: &str,
            generation: u64,
        ) -> SourceState {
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
                plan_hash: identity::plan_hash(&config, source),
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

        fn seed_pending(&self, source_id: &str, rows: &[NewPending]) -> Vec<PendingRow> {
            let source_id = source_id.to_string();
            self.tx(|tx| TaskStore::replace_source_pending_tx(tx, &source_id, rows))
                .expect("写入 pending");
            self.state
                .task_store
                .pending_for_source(source_id.as_str())
                .expect("查询 pending")
        }

        fn put_result(&self, result: &QualityResult) {
            let result = result.clone();
            self.tx(|tx| self.state.quality_store.upsert_many_tx(tx, &[result]))
                .expect("写入结果");
        }

        fn meta(&self, key: &str) -> Option<String> {
            self.state.quality_store.meta_get(key).expect("查询元数据")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn quality_config() -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.queue_enabled = true;
        config.quality.schedule = "interval".into();
        config.quality.interval_hours = 6;
        config.quality.probe_mode = "reachability".into();
        config
    }

    fn sync_source(id: &str, enabled: bool) -> PlaylistSource {
        PlaylistSource {
            id: id.into(),
            enabled,
            mode: "sync".into(),
            ..PlaylistSource::default()
        }
    }

    fn channel(id: &str, source_id: &str, source_key: &str, url: &str) -> Channel {
        Channel {
            id: id.into(),
            name: id.into(),
            url: url.into(),
            source_id: source_id.into(),
            source_key: source_key.into(),
            sync_follow: true,
            ..Channel::default()
        }
    }

    fn group(id: &str, channels: Vec<Channel>) -> Group {
        Group {
            id: id.into(),
            name: id.into(),
            channels,
            ..Group::default()
        }
    }

    fn planned_payload(key: &str, url: &str, source_group: &str, merge_id: &str) -> PendingPayload {
        PendingPayload {
            channel: PlannedChannel {
                key: key.into(),
                id_base: format!("id-{key}"),
                name: format!("频道{key}"),
                source_name: format!("频道{key}"),
                rule_key: format!("id:{key}"),
                output_hidden: false,
                url: url.into(),
                source_group: source_group.into(),
                target: format!("group:{source_group}"),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            },
            group: PlannedGroup {
                original: source_group.into(),
                target: format!("group:{source_group}"),
                name: source_group.into(),
                merge_id: merge_id.into(),
                count: 1,
                quality: None,
            },
        }
    }

    fn new_pending(
        state: &SourceState,
        key: &str,
        url: &str,
        source_group: &str,
        merge_id: &str,
        next_due: i64,
    ) -> NewPending {
        let payload = planned_payload(key, url, source_group, merge_id);
        NewPending {
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation: state.generation,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: key.into(),
            candidate_fingerprint: format!("pending-{key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: state.plan_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due,
        }
    }

    #[test]
    fn cron_is_due_after_previous_boundary() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.schedule = "cron".into();
        config.quality.cron = "0 * * * *".into();
        let now = 1_700_000_000;
        let offset = config.server.timezone_offset_hours as i64;
        let prev = crate::cron::cron_prev(&config.quality.cron, now, offset).expect("上次触发");
        assert!(
            schedule_due(&config, prev.saturating_sub(1), now),
            "上次运行早于最近触发边界时应到期"
        );
        assert!(
            !schedule_due(&config, prev, now),
            "本小时已经运行过时不应重复触发"
        );
    }

    #[test]
    fn required_probe_mode_promotes_for_speed_and_resolution_rules() {
        let mut config = Config::default();
        let mut rules = EffectiveRules::default();
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Reachability,
            "没有阈值时沿用配置档位"
        );
        rules.min_speed_mib = 1.0;
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Speed,
            "速率规则至少测速"
        );
        rules.min_speed_mib = 0.0;
        rules.max_resolution_px = Some(1920 * 1080);
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Playlist,
            "分辨率规则至少读清单"
        );
        config.quality.probe_mode = "playlist".into();
        rules.resolution_speed_map.insert(1280 * 720, 1.0);
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Speed,
            "分辨率速率映射至少测速"
        );
    }

    #[test]
    fn fallback_speed_promotes_probe_mode() {
        let config = Config::default();
        let rules = EffectiveRules {
            fallback_speed_mib: 0.8,
            ..Default::default()
        };
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Speed,
            "只设置兜底速率也必须测速"
        );
    }

    #[test]
    fn full_probe_mode_stays_full() {
        let mut config = Config::default();
        config.quality.probe_mode = "full".into();
        assert_eq!(probe_mode("full"), ProbeMode::Full);
        assert_eq!(
            required_probe_mode(&config, &EffectiveRules::default()),
            ProbeMode::Full,
            "配置 full 时沿用 full"
        );
        let rules = EffectiveRules {
            fallback_speed_mib: 0.8,
            ..Default::default()
        };
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Full,
            "兜底速率不得降低 full 档"
        );
    }

    #[test]
    fn next_run_interval_and_cron() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.schedule = "interval".into();
        config.quality.interval_hours = 6;
        assert_eq!(next_run_at(&config, 100, 200), Some(100 + 6 * 3600));

        config.quality.schedule = "cron".into();
        config.quality.cron = "0 * * * *".into();
        let next = next_run_at(&config, 0, 1_700_000_000).expect("next");
        assert!(next > 1_700_000_000);
    }

    #[test]
    fn disabled_config_means_measure_only() {
        let mut config = Config::default();
        config.quality.enabled = false;
        assert!(measure_only_for(&config));
        config.quality.enabled = true;
        assert!(!measure_only_for(&config));
    }

    #[test]
    fn run_limit_follows_budget_and_count_cap() {
        assert_eq!(run_limit(64, 8.0, 0), 8);
        assert_eq!(run_limit(64, 8.0, 3), 3);
        assert_eq!(run_limit(0, 8.0, 5), 5);
        assert_eq!(run_limit(64, 0.0, 0), usize::MAX);
    }

    #[test]
    fn run_limit_keeps_one_channel_for_small_budget() {
        // 预算小于单频道估算时仍要跑一个，否则功能静默失效。
        assert_eq!(run_limit(4, 8.0, 0), 1);
        assert_eq!(run_limit(1, 8.0, 3), 1);
    }

    #[test]
    fn scope_exists_checks_config_ids() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            channels: vec![Channel {
                id: "c".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        config
            .playlist
            .sources
            .push(crate::config::model::PlaylistSource {
                id: "s".into(),
                ..Default::default()
            });
        let fixture = Fixture::new(config.clone());
        let pending = &fixture.state.task_store;
        assert!(scope_exists(&config, pending, &RunScope::All));
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Source("s".into())
        ));
        assert!(!scope_exists(
            &config,
            pending,
            &RunScope::Source("x".into())
        ));
        assert!(scope_exists(&config, pending, &RunScope::Group("g".into())));
        assert!(!scope_exists(
            &config,
            pending,
            &RunScope::Group("x".into())
        ));
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Channel("g".into(), "c".into())
        ));
        assert!(!scope_exists(
            &config,
            pending,
            &RunScope::Channel("g".into(), "x".into())
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn url_change_pending(
        state: &SourceState,
        existing_gid: &str,
        existing_cid: &str,
        existing_key: &str,
        existing_url: &str,
        planned_key: &str,
        new_url: &str,
        source_group: &str,
        merge_id: &str,
        next_due: i64,
    ) -> NewPending {
        let payload = planned_payload(planned_key, new_url, source_group, merge_id);
        NewPending {
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation: state.generation,
            kind: PendingKind::UrlChange,
            existing_gid: existing_gid.into(),
            existing_cid: existing_cid.into(),
            existing_key: existing_key.into(),
            existing_url_hash: url_hash_hex(existing_url),
            planned_key: planned_key.into(),
            candidate_fingerprint: format!("pending-{planned_key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: state.plan_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due,
        }
    }

    fn manual_channel(id: &str, url: &str) -> Channel {
        Channel {
            id: id.into(),
            name: id.into(),
            url: url.into(),
            ..Channel::default()
        }
    }

    #[tokio::test]
    async fn periodic_due_registers_all_parent_with_source_and_manual_children() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.groups.push(group(
            "g1",
            vec![channel("c1", "s1", "k1", "http://up/c1.m3u8")],
        ));
        config.groups.push(group(
            "g2",
            vec![channel("c2", "s2", "k2", "http://up/c2.m3u8")],
        ));
        config.groups.push(Group {
            id: "gm".into(),
            name: "手动组".into(),
            channels: vec![manual_channel("m1", "http://up/m1.m3u8")],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        assert!(check_periodic_due(state, now), "无 last_run_at 时周期到期");
        assert_eq!(fixture.meta("last_run_at"), None);
        let run_id = enqueue_periodic_all(state, now).expect("周期父运行");
        let snapshot = state
            .quality_queue
            .parent_snapshot(&run_id, now)
            .expect("父运行快照");
        assert_eq!(snapshot.kind, ParentKind::Periodic);
        assert_eq!(snapshot.trigger, super::super::engine::RunTrigger::Schedule);
        assert_eq!(snapshot.scope, RunScope::All);
        assert_eq!(snapshot.state, ParentState::Active);
        let children: Vec<SlotKey> = snapshot
            .children
            .iter()
            .map(|child| child.slot.clone())
            .collect();
        assert_eq!(
            children,
            vec![
                SlotKey::Source("s1".into()),
                SlotKey::Source("s2".into()),
                SlotKey::ManualChannel {
                    gid: "gm".into(),
                    cid: "m1".into(),
                },
            ]
        );
        assert_eq!(fixture.meta("last_run_at"), None, "入队时不写 last_run_at");
        assert_eq!(
            enqueue_periodic_all(state, now),
            None,
            "已有周期父运行时不重复入队"
        );

        state
            .quality_store
            .meta_set("last_run_at", &now.to_string())
            .expect("写 last_run_at");
        assert!(
            !check_periodic_due(state, now),
            "本轮已运行且间隔未到时不再触发"
        );
    }

    #[tokio::test]
    async fn queue_path_starts_workers_when_quality_disabled() {
        let mut config = quality_config();
        config.quality.enabled = false;
        let fixture = Fixture::new(config);
        let state = fixture.state.clone();
        let config = state.snapshot();
        assert!(!state
            .quality_workers_started
            .load(std::sync::atomic::Ordering::SeqCst));
        queue_loop_tick(&state, &config, fixture.now);
        assert!(
            state
                .quality_workers_started
                .load(std::sync::atomic::Ordering::SeqCst),
            "queue_enabled 时即使质量关闭也必须启动 worker 池"
        );
        assert!(
            state.quality_queue.parent_runs(fixture.now).is_empty(),
            "质量关闭时不得入队周期父运行"
        );
    }

    #[tokio::test]
    async fn enqueue_manual_run_positions_and_defaults() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.groups.push(group(
            "g1",
            vec![channel("c1", "s1", "k1", "http://up/c1.m3u8")],
        ));
        config.groups.push(group(
            "g2",
            vec![channel("c2", "s2", "k2", "http://up/c2.m3u8")],
        ));
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        fixture.seed_source_state("s1", "inc1", 1);
        fixture.seed_source_state("s2", "inc2", 1);

        let first =
            enqueue_manual_run(state, RunScope::Source("s1".into()), true).expect("首次手动入队");
        assert_eq!(first.run_id, first.parent_run_id);
        assert_eq!(first.position, 0);
        assert_eq!(first.queued, 0);
        assert!(first.bypass_cache);
        assert!(!first.measure_only);
        let first_snapshot = state
            .quality_queue
            .parent_snapshot(&first.run_id, now)
            .expect("首个父运行");
        assert_eq!(first_snapshot.state, ParentState::Active);
        assert_eq!(first_snapshot.kind, ParentKind::Manual);
        assert!(first_snapshot.bypass_cache);
        assert!(first_snapshot.include_not_due);

        let second =
            enqueue_manual_run(state, RunScope::Source("s2".into()), true).expect("排队手动入队");
        assert_eq!(second.position, 1);
        assert_eq!(second.queued, 0);
        assert_eq!(
            state
                .quality_queue
                .parent_snapshot(&second.run_id, now)
                .expect("第二个父运行")
                .state,
            ParentState::Queued
        );

        let third =
            enqueue_manual_run(state, RunScope::Group("g2".into()), false).expect("不同范围排队");
        assert_eq!(third.position, 2);
        assert_eq!(third.queued, 1);
        assert!(!third.bypass_cache);

        let replaced = enqueue_manual_run(state, RunScope::Source("s2".into()), true)
            .expect("同范围替换排队手动");
        assert_ne!(replaced.run_id, second.run_id);
        assert_eq!(replaced.position, 1);
        assert_eq!(replaced.queued, 0);
        assert_eq!(
            state
                .quality_queue
                .parent_snapshot(&second.run_id, now)
                .expect("旧父运行")
                .state,
            ParentState::Cancelled
        );
        let third_after = state
            .quality_queue
            .parent_snapshot(&third.run_id, now)
            .expect("第三个父运行");
        assert_eq!(third_after.state, ParentState::Queued);

        let mut disabled = (*state.snapshot()).clone();
        disabled.quality.queue_enabled = false;
        let disabled_fixture = Fixture::new(disabled);
        assert!(matches!(
            enqueue_manual_run(&disabled_fixture.state, RunScope::All, true),
            Err(ManualRunError::QueueDisabled)
        ));
    }

    #[tokio::test]
    async fn enqueue_manual_run_rejects_invalid_missing_and_inactive_scope() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.groups.push(group(
            "g1",
            vec![channel("c1", "s1", "k1", "http://up/c1.m3u8")],
        ));
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        assert!(matches!(
            enqueue_manual_run(state, RunScope::Channel(String::new(), "c".into()), true),
            Err(ManualRunError::InvalidScope)
        ));
        assert!(matches!(
            enqueue_manual_run(state, RunScope::Source("missing".into()), true),
            Err(ManualRunError::ScopeMissing)
        ));
        assert!(matches!(
            enqueue_manual_run(state, RunScope::Source("s2".into()), true),
            Err(ManualRunError::NoActive)
        ));
    }

    #[test]
    fn scope_active_checks_include_pending_only_candidates() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        let mut source3 = sync_source("s3", true);
        source3.quality_groups.insert("免检组".into(), false);
        config.playlist.sources.push(source3);
        config.groups.push(Group {
            id: "g_target".into(),
            name: "目标组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            channels: Vec::new(),
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let state1 = fixture.seed_source_state("s1", "inc1", 1);
        let state3 = fixture.seed_source_state("s3", "inc3", 1);
        fixture.seed_pending(
            "s1",
            &[
                new_pending(
                    &state1,
                    "k1",
                    "http://up/k1.m3u8",
                    "目标组",
                    "g_target",
                    fixture.now,
                ),
                url_change_pending(
                    &state1,
                    "g_target",
                    "c_pending",
                    "k_old",
                    "http://up/old.m3u8",
                    "k_new",
                    "http://up/new.m3u8",
                    "目标组",
                    "g_target",
                    fixture.now,
                ),
            ],
        );
        fixture.seed_pending(
            "s3",
            &[new_pending(
                &state3,
                "k3",
                "http://up/k3.m3u8",
                "免检组",
                "g_missing",
                fixture.now,
            )],
        );
        let config = state.snapshot();
        let pending = &state.task_store;
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Source("s1".into())
        ));
        assert!(
            scope_has_active(&config, pending, &RunScope::Source("s1".into())),
            "仅有 pending 新候选的源范围应视为活跃"
        );
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Source("s2".into())
        ));
        assert!(!scope_has_active(
            &config,
            pending,
            &RunScope::Source("s2".into())
        ));
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Group("g_target".into())
        ));
        assert!(
            scope_has_active(&config, pending, &RunScope::Group("g_target".into())),
            "目标解析到该分组的 pending 候选计入活跃"
        );
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Channel("g_target".into(), "c_pending".into())
        ));
        assert!(
            scope_has_active(
                &config,
                pending,
                &RunScope::Channel("g_target".into(), "c_pending".into())
            ),
            "pending 现有身份计入活跃"
        );
        assert!(!scope_has_active(
            &config,
            pending,
            &RunScope::Source("s3".into())
        ));
        assert!(scope_exists(&config, pending, &RunScope::All));
        assert!(scope_has_active(&config, pending, &RunScope::All));

        let mut empty = (*config).clone();
        empty.playlist.sources.clear();
        empty.groups.clear();
        assert!(!scope_exists(&empty, pending, &RunScope::All));
    }

    #[test]
    fn build_detect_work_filters_and_skips_pending_url_change_old_channels() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s_off", false));
        config.groups.push(Group {
            id: "g_arch".into(),
            name: "归档组".into(),
            access: "archived".into(),
            channels: vec![channel("c_arch", "s1", "k_arch", "http://up/arch.m3u8")],
            ..Group::default()
        });
        config.groups.push(Group {
            id: "g_pass".into(),
            name: "直通组".into(),
            mode: "passthrough".into(),
            offline_on_fail: true,
            channels: vec![manual_channel("m_pass", "http://up/pass.m3u8")],
            ..Group::default()
        });
        config.groups.push(group(
            "g_off",
            vec![channel("c_off", "s_off", "k_off", "http://up/off.m3u8")],
        ));
        let mut c_exempt = channel("c_exempt", "s1", "k_exempt", "http://up/exempt.m3u8");
        c_exempt.quality = Some(QualityOverride {
            enabled: Some(false),
            ..QualityOverride::default()
        });
        config.groups.push(group(
            "g_main",
            vec![
                channel("c_ok", "s1", "k_ok", "http://up/ok.m3u8"),
                channel("c_empty", "s1", "k_empty", ""),
                c_exempt,
                channel("c_old", "s1", "k_old", "http://up/old.m3u8"),
                channel("c_fresh", "s1", "k_fresh", "http://up/fresh.m3u8"),
            ],
        ));
        config.groups.push(Group {
            id: "g_manual".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![manual_channel("m1", "http://up/m1.m3u8")],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        let state_row = fixture.seed_source_state("s1", "inc", 1);
        let config = state.snapshot();
        let main = config.group("g_main").expect("主分组");
        let fresh = main
            .channels
            .iter()
            .find(|channel| channel.id == "c_fresh")
            .expect("fresh 频道");
        let probe = ProbeSignature::from_config(&config, false);
        let rules = effective_rules(&config, main, fresh);
        fixture.put_result(&QualityResult {
            key: "sync:s1:k_fresh".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "k_fresh".into(),
            gid: "g_main".into(),
            cid: "c_fresh".into(),
            name: "c_fresh".into(),
            target_group: "g_main".into(),
            url_hash: url_hash_hex(&fresh.url),
            action: "admitted".into(),
            reason: "pass".into(),
            ok: true,
            checked_at: now - 60,
            next_check_at: now + 3_600,
            rule_hash: rule_hash(&rules, &probe),
            measured_at: now - 60,
            source_generation: 1,
            guard_scope: "source".into(),
            ..QualityResult::default()
        });
        let rows = fixture.seed_pending(
            "s1",
            &[
                new_pending(
                    &state_row,
                    "planned-due",
                    "http://up/due.m3u8",
                    "目标组",
                    "g_main",
                    now - 10,
                ),
                new_pending(
                    &state_row,
                    "planned-later",
                    "http://up/later.m3u8",
                    "目标组",
                    "g_main",
                    now + 9_999,
                ),
                url_change_pending(
                    &state_row,
                    "g_main",
                    "c_old",
                    "k_old",
                    "http://up/old.m3u8",
                    "planned-url",
                    "http://up/new.m3u8",
                    "目标组",
                    "g_main",
                    now,
                ),
            ],
        );
        let id_of = |key: &str| {
            rows.iter()
                .find(|row| row.planned_key == key)
                .expect("pending 行")
                .id
        };
        let work = build_detect_work(
            state,
            &config,
            &RunScope::Source("s1".into()),
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("周期检测工作项");
        let by_slot: BTreeMap<SlotKey, Vec<super::super::worker::WorkItem>> =
            work.into_iter().collect();
        assert_eq!(
            by_slot.keys().cloned().collect::<Vec<_>>(),
            vec![SlotKey::Source("s1".into())]
        );
        let items = by_slot.get(&SlotKey::Source("s1".into())).expect("源槽");
        let keys: Vec<&str> = items
            .iter()
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert!(keys.contains(&"sync:s1:k_ok"), "普通到期频道参与");
        assert!(keys.contains(&"planned-due"), "到期 pending 新候选参与");
        assert!(keys.contains(&"planned-url"), "pending URL 变化参与");
        for skipped in [
            "sync:s1:k_empty",
            "sync:s1:k_exempt",
            "sync:s1:k_arch",
            "sync:s1:k_off",
            "sync:s1:k_old",
            "sync:s1:k_fresh",
            "planned-later",
        ] {
            assert!(!keys.contains(&skipped), "{skipped} 不应参与周期检测");
        }
        let ok_item = items
            .iter()
            .find(|item| item.candidate.key == "sync:s1:k_ok")
            .expect("c_ok 工作项");
        assert_eq!(ok_item.class, WorkItemClass::Materialized);
        assert_eq!(ok_item.pending_id, None);
        assert!(ok_item.payload.is_none());
        assert_eq!(ok_item.identity_key, "k_ok");
        assert!(ok_item
            .candidate_fingerprint
            .as_deref()
            .is_some_and(|value| !value.is_empty()));
        let due_item = items
            .iter()
            .find(|item| item.candidate.key == "planned-due")
            .expect("due pending 工作项");
        assert_eq!(due_item.class, WorkItemClass::PendingNew);
        assert_eq!(due_item.pending_id, Some(id_of("planned-due")));
        assert!(due_item.payload.is_some());
        assert_eq!(due_item.identity_key, "planned-due");
        assert!(due_item
            .candidate_fingerprint
            .as_deref()
            .is_some_and(|value| !value.is_empty()));
        let url_item = items
            .iter()
            .find(|item| item.candidate.key == "planned-url")
            .expect("URL 变化工作项");
        assert_eq!(url_item.class, WorkItemClass::PendingUrlChange);
        assert_eq!(url_item.pending_id, Some(id_of("planned-url")));
        assert_eq!(url_item.identity_key, "k_old");
        assert_eq!(url_item.candidate.url, "http://up/new.m3u8");
        assert_eq!(
            url_item.candidate.existing_url.as_deref(),
            Some("http://up/old.m3u8")
        );

        let manual = build_detect_work(
            state,
            &config,
            &RunScope::Source("s1".into()),
            TaskTrigger::Manual,
            true,
            false,
            now,
        )
        .expect("手动检测工作项");
        let manual_keys: Vec<&str> = manual
            .iter()
            .flat_map(|(slot, items)| {
                assert_eq!(slot, &SlotKey::Source("s1".into()));
                items.iter().map(|item| item.candidate.key.as_str())
            })
            .collect();
        assert!(manual_keys.contains(&"sync:s1:k_fresh"));
        assert!(manual_keys.contains(&"planned-later"));
        assert!(!manual_keys.contains(&"sync:s1:k_old"));
        assert!(!manual_keys.contains(&"sync:s1:k_exempt"));

        let all_work = build_detect_work(
            state,
            &config,
            &RunScope::All,
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("全部检测工作项");
        let all_slots: BTreeMap<SlotKey, Vec<super::super::worker::WorkItem>> =
            all_work.into_iter().collect();
        assert!(all_slots.contains_key(&SlotKey::Source("s1".into())));
        assert!(!all_slots.contains_key(&SlotKey::Source("s_off".into())));
        assert!(
            all_slots
                .get(&SlotKey::ManualChannel {
                    gid: "g_pass".into(),
                    cid: "m_pass".into(),
                })
                .is_none_or(|items| items.is_empty()),
            "passthrough 手动频道不产生工作项"
        );
        let manual_slot = SlotKey::ManualChannel {
            gid: "g_manual".into(),
            cid: "m1".into(),
        };
        let manual_items = all_slots.get(&manual_slot).expect("手动频道槽");
        assert_eq!(manual_items.len(), 1);
        assert_eq!(manual_items[0].class, WorkItemClass::ManualChannel);
        assert_eq!(manual_items[0].candidate.key, "channel:g_manual/m1");

        let mut disabled = (*config).clone();
        disabled.quality.enabled = false;
        let without_measure = build_detect_work(
            state,
            &disabled,
            &RunScope::Source("s1".into()),
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("规则关闭周期检测");
        assert!(
            without_measure
                .iter()
                .flat_map(|(_, items)| items.iter())
                .all(|item| item.class != WorkItemClass::Materialized),
            "规则关闭且非 measure_only 时不取物化频道"
        );
        let with_measure = build_detect_work(
            state,
            &disabled,
            &RunScope::Source("s1".into()),
            TaskTrigger::Manual,
            true,
            true,
            now,
        )
        .expect("measure_only 检测");
        let measure_keys: Vec<&str> = with_measure
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert!(measure_keys.contains(&"sync:s1:k_ok"));
        assert!(measure_keys.contains(&"sync:s1:k_fresh"));
        assert!(!measure_keys.contains(&"sync:s1:k_exempt"));
        assert!(!measure_keys.contains(&"sync:s1:k_old"));
    }
}
