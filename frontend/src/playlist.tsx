/** 订阅源：聚合与托管共同形成一个总清单。 */

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';

import { api, ApiError } from './api';
import type { ChannelOverride, GroupMatchRule, NameRule, QualityOverrideLike } from './api';
import { modeText } from './modes';
import { DailyTimesInput } from './daily-times';
import { Icon } from './icons';
import { NameRuleEditor } from './name-rules';
import { PatternListEditor } from './pattern-list';
import { GroupMatchesEditor, groupMatchError } from './group-matches';
import type { GroupMatchSaveIssue } from './group-matches';
import { SourceWorkspace } from './source/workspace';
import { SourceExportDialog, SourceImportWizard } from './source-profile';
import type { EditableRule, WorkspaceTab } from './source/model';
import {
  cleanDailyTimes,
  cleanSource,
  editableRulesFromWire,
  wireRulesFromEditable,
} from './source/model';
import { firstNameRuleError } from './source/nameRulesCore.js';
import { clearSnapshots, dropSnapshot } from './source/snapshot';
import {
  Badge,
  Card,
  Confirm,
  Empty,
  Field,
  HoverTip,
  Loading,
  Modal,
  NumberBox,
  NumberInput,
  PageHead,
  Select,
  Switch,
  Tip,
  useToast,
} from './ui';

export type Source = {
  id: string;
  name: string;
  url: string;
  enabled: boolean;
  ttl_secs: number;
  group_mode: string;
  merge_group: string;
  unlisted_groups: string;
  group_map: Record<string, string>;
  include: string[];
  exclude: string[];
  group_include: Record<string, string[]>;
  mode: string;
  schedule: string;
  sync_interval_secs: number;
  sync_daily_times: string[];
  group_prefix: string;
  playback_mode: string;
  format: string;
  position: string;
  headers: string[];
  proxy?: {
    kind: string;
    addr: string;
    username?: string | null;
    password?: string | null;
  } | null;
  max_channels: number;
  merge_into: Record<string, string>;
  merge_new: Record<string, string>;
  name_rules: NameRule[];
  channel_overrides: Record<string, ChannelOverride>;
  quality?: QualityOverrideLike | null;
  quality_groups?: Record<string, boolean>;
  quality_channels?: Record<string, boolean>;
};

type GlobalCfg = {
  merge_ttl_secs: number;
  merge_position: string;
  global_exclude: string[];
  name_rules: EditableRule[];
  group_matches: GroupMatchRule[];
  sync_enabled: boolean;
  sync_schedule: string;
  sync_interval_secs: number;
  sync_daily_times: string[];
  sync_allow_empty: boolean;
  sync_warn_removal_ratio: number;
  sync_max_channels: number;
  sync_total_warn: number;
  sync_concurrency: number;
  sync_fetch_timeout_secs: number;
};

type GlobalResponse = Omit<GlobalCfg, 'name_rules'> & {
  name_rules?: NameRule[];
  sources?: Partial<Source>[];
};

type Status = {
  id: string;
  mode: string;
  /** 后端按已保存配置计算的可回填频道数。 */
  backfill_count: number;
  error: string | null;
  channels: number;
  groups: number;
  last_ok: number;
  last_try: number;
  last_sync: number;
  added: number;
  updated: number;
  removed: number;
  skipped_removals: number;
  needs_review: boolean;
  zero_blocked: boolean;
  shrink_permille: number;
  duration_ms: number;
  syncing: boolean;
  queued: boolean;
  next_sync: number;
  /** 门控阶段与进度。 */
  gate_phase: string;
  gate_tested: number;
  gate_remaining: number;
};

type ExistingGroup = {
  id: string;
  name: string;
  origin?: string;
  source_id?: string;
  source_group?: string;
  channels?: {
    id: string;
    mode?: string | null;
    source_id?: string;
    sync_follow?: boolean;
    mode_source?: string;
    extra?: Record<string, unknown>;
  }[];
};

/** 从当前同步频道提取每个源的上游分组及频道数。 */
function buildSourceGroups(
  groups: ExistingGroup[],
): Record<string, { name: string; count: number }[]> {
  const map = new Map<string, Map<string, number>>();
  const add = (sourceId: string, name: string, count: number) => {
    const trimmed = name.trim();
    if (!sourceId || !trimmed) return;
    const byGroup = map.get(sourceId) ?? new Map<string, number>();
    byGroup.set(trimmed, (byGroup.get(trimmed) ?? 0) + count);
    map.set(sourceId, byGroup);
  };
  for (const group of groups) {
    if (group.source_id && group.source_group) {
      add(group.source_id, group.source_group, 0);
    }
    for (const channel of group.channels ?? []) {
      const sourceId = channel.source_id || group.source_id || '';
      const raw = channel.extra?.group_title;
      const title =
        typeof raw === 'string' && raw.trim() !== ''
          ? raw
          : group.source_group ?? '';
      add(sourceId, title, 1);
    }
  }
  return Object.fromEntries(
    [...map.entries()].map(([sourceId, byGroup]) => [
      sourceId,
      [...byGroup.entries()]
        .map(([name, count]) => ({ name, count }))
        .sort((left, right) => left.name.localeCompare(right.name)),
    ]),
  );
}

const WORKSPACE_TABS: WorkspaceTab[] = [
  'basic',
  'channels',
  'names',
  'sync',
  'advanced',
  'preview',
];

type SubsRoute =
  | { kind: 'list' }
  | { kind: 'new'; tab: WorkspaceTab }
  | { kind: 'edit'; id: string; tab: WorkspaceTab };

function parseWorkspaceTab(raw: string | undefined, fallback: WorkspaceTab): WorkspaceTab {
  return WORKSPACE_TABS.includes(raw as WorkspaceTab)
    ? (raw as WorkspaceTab)
    : fallback;
}

/** 解析 `#/subs`、`#/subs/new/<tab>`、`#/subs/<id>/<tab>`。 */
function routeFromHash(hash = window.location.hash): SubsRoute {
  const raw = hash.replace(/^#\/?/, '').split('?')[0];
  const parts = raw.split('/').filter(Boolean);
  if (parts[0] !== 'subs') return { kind: 'list' };
  if (!parts[1]) return { kind: 'list' };
  if (parts[1] === 'new') {
    return { kind: 'new', tab: parseWorkspaceTab(parts[2], 'basic') };
  }
  return {
    kind: 'edit',
    id: decodeURIComponent(parts[1]),
    tab: parseWorkspaceTab(parts[2], 'channels'),
  };
}


function backfillModeText(mode: string): string {
  return mode === 'auto' || mode === ''
    ? '自动选择（.mpd → dash，其他 → proxy）'
    : modeText(mode);
}

type Pending = {
  kind: 'delete';
  id: string;
  name: string;
  channels: number;
};

/** 全局同步间隔的单位。存储仍以秒为单位。 */
const INTERVAL_UNITS = [
  { value: 'minute', label: '分钟', secs: 60 },
  { value: 'hour', label: '小时', secs: 3600 },
  { value: 'day', label: '天', secs: 86_400 },
] as const;

type IntervalUnit = (typeof INTERVAL_UNITS)[number]['value'];

const INTERVAL_MIN_SECS = 300;
const INTERVAL_MAX_SECS = 2_592_000;

/** 选择能整除当前秒数的最大单位，便于阅读。 */
function intervalUnitOf(secs: number): IntervalUnit {
  if (secs > 0 && secs % 86_400 === 0) return 'day';
  if (secs > 0 && secs % 3600 === 0) return 'hour';
  return 'minute';
}

function intervalFactorOf(unit: IntervalUnit): number {
  return INTERVAL_UNITS.find((item) => item.value === unit)?.secs ?? 3600;
}

/** 秒数换算为当前单位下的显示值，最多保留四位小数。 */
function intervalValueOf(secs: number, unit: IntervalUnit): number {
  return Math.round((secs / intervalFactorOf(unit)) * 10_000) / 10_000;
}

const GLOBAL_DEFAULT: GlobalCfg = {
  merge_ttl_secs: 300,
  merge_position: 'bottom',
  global_exclude: [],
  name_rules: [],
  group_matches: [],
  sync_enabled: true,
  sync_schedule: 'interval',
  sync_interval_secs: 21600,
  sync_daily_times: ['03:30'],
  sync_allow_empty: false,
  sync_warn_removal_ratio: 0.2,
  sync_max_channels: 20000,
  sync_total_warn: 5000,
  sync_concurrency: 1,
  sync_fetch_timeout_secs: 25,
};

function blankSource(): Source {
  return {
    id: '',
    name: '',
    url: '',
    enabled: true,
    ttl_secs: 0,
    group_mode: 'keep',
    merge_group: '',
    unlisted_groups: 'keep',
    group_map: {},
    include: [],
    exclude: [],
    group_include: {},
    // 新源默认托管：频道落盘后才能分组、授权、设节目单。
    mode: 'sync',
    schedule: 'inherit',
    sync_interval_secs: 0,
    sync_daily_times: [],
    group_prefix: '',
    playback_mode: 'auto',
    format: 'auto',
    position: '',
    headers: [],
    proxy: null,
    max_channels: 0,
    merge_into: {},
    merge_new: {},
    name_rules: [],
    channel_overrides: {},
    quality: null,
    quality_groups: {},
    quality_channels: {},
  };
}

function when(value: number): string {
  if (!value) return '—';
  return new Date(value * 1000).toLocaleString();
}

function sourceModeBadge(source: Source) {
  return source.mode === 'sync' ? (
    <Badge tone="info">托管</Badge>
  ) : (
    <Badge tone="muted">聚合</Badge>
  );
}

type StatusView = { tone: string; label: string; hint: string; note?: string };

/** 相对时间（秒）。状态每 5 秒轮询一次，显示会跟着刷新。 */
function ago(value: number): string {
  if (!value) return '—';
  const seconds = Math.max(0, Math.round(Date.now() / 1000 - value));
  if (seconds < 60) return `${seconds} 秒前`;
  if (seconds < 3600) return `${Math.round(seconds / 60)} 分钟前`;
  if (seconds < 86400) return `${Math.round(seconds / 3600)} 小时前`;
  return `${Math.round(seconds / 86400)} 天前`;
}

/** 最近一次同步的增删摘要。 */
function deltaText(status: Status): string {
  const parts: string[] = [];
  if (status.added) parts.push(`新增 ${status.added}`);
  if (status.updated) parts.push(`更新 ${status.updated}`);
  if (status.removed) parts.push(`移除 ${status.removed}`);
  return parts.join('，') || '无变化';
}

/** 状态徽章的文字、颜色、悬停说明与行内摘要。只算一次，避免两处规则漂移。 */
function statusView(status?: Status, warnRatio = 0.2): StatusView | null {
  if (!status) return null;
  const sync = status.mode === 'sync';
  if (status.syncing) {
    const gating = status.gate_phase === 'gating';
    const tested = status.gate_tested ?? 0;
    return {
      tone: 'info',
      label: '同步中',
      hint: gating
        ? '正在执行质量门控探测。停用源可中止本轮。'
        : '正在抓取上游并写入本地频道。',
      note:
        gating && tested > 0
          ? `已探测 ${tested} 个频道`
          : gating
            ? '质量门控探测中'
            : '正在抓取上游',
    };
  }
  if (status.queued) {
    return {
      tone: 'info',
      label: '排队中',
      hint: '已有同步任务在运行。这个源会等前一个任务结束后执行。',
      note: '等待前一个任务完成',
    };
  }
  if (status.error) {
    return {
      tone: 'danger',
      label: sync ? '同步失败' : '抓取失败',
      hint: status.needs_review
        ? `${status.error} 另外，源返回空清单，本地频道已保留。`
        : status.error,
      note: status.error,
    };
  }
  if (status.needs_review) {
    return {
      tone: 'warn',
      label: '待确认',
      hint: '源返回空清单。本地频道已保留。如需接受空清单，请开启全局「允许空清单清空」。',
      note: '空清单，本地频道已保留',
    };
  }
  const threshold = Math.max(0, Math.round(warnRatio * 1000));
  if (status.shrink_permille > 0 && status.shrink_permille >= threshold) {
    return {
      tone: 'warn',
      label: '频道变少',
      hint: `最近一次同步移除了 ${(status.shrink_permille / 10).toFixed(1)}% 的频道。`,
      note: `移除 ${(status.shrink_permille / 10).toFixed(1)}% 的频道`,
    };
  }
  if (status.zero_blocked) {
    return {
      tone: 'warn',
      label: '空清单',
      hint: '源返回空清单。本地频道已保留。',
      note: '本地频道已保留',
    };
  }
  // 同步源用 last_sync，聚合源用 last_ok。
  const last = status.last_sync || status.last_ok;
  if (last > 0) {
    return {
      tone: 'ok',
      label: sync ? '同步完成' : '正常',
      hint: sync
        ? `最近一次同步成功：${when(last)}。${deltaText(status)}。`
        : `最近一次抓取成功：${when(last)}。`,
      note: sync ? deltaText(status) : undefined,
    };
  }
  return {
    tone: 'muted',
    label: sync ? '未同步' : '—',
    hint: sync ? '还没有同步过。点「立即同步」开始。' : '还没有抓取记录。',
  };
}

type StatusCategory = 'ok' | 'running' | 'attention' | 'idle';

/** 列表筛选用的粗分类。状态文案规则只在 statusView 维护一份。 */
function statusCategory(view: StatusView | null): StatusCategory {
  if (!view) return 'idle';
  if (view.tone === 'ok') return 'ok';
  if (view.tone === 'info') return 'running';
  if (view.tone === 'warn' || view.tone === 'danger') return 'attention';
  return 'idle';
}

export function PlaylistPage({
  onDirtyChange,
}: {
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const [global, setGlobal] = useState<GlobalCfg>(GLOBAL_DEFAULT);
  const [intervalUnit, setIntervalUnit] = useState<IntervalUnit>(() =>
    intervalUnitOf(GLOBAL_DEFAULT.sync_interval_secs),
  );
  const [sources, setSources] = useState<Source[]>([]);
  /** 首次读取订阅源；之后操作后的刷新保留页面。 */
  const [loading, setLoading] = useState(true);
  const [statuses, setStatuses] = useState<Record<string, Status>>({});
  const [pending, setPending] = useState<Pending | null>(null);
  const [ruleDeleteConfirm, setRuleDeleteConfirm] = useState<Source | null>(null);
  const [profileExportOpen, setProfileExportOpen] = useState(false);
  const [profileImportOpen, setProfileImportOpen] = useState(false);
  const [allGroups, setAllGroups] = useState<ExistingGroup[]>([]);
  const [unauthorizedSync, setUnauthorizedSync] = useState(0);
  /** 正在切换启用状态的源 id。 */
  const [toggling, setToggling] = useState('');
  const { node, ok, err } = useToast();
  const [route, setRoute] = useState<SubsRoute>(() => routeFromHash());
  const routeRef = useRef(route);
  routeRef.current = route;
  const [workspaceKey, setWorkspaceKey] = useState(0);
  const [pendingLeave, setPendingLeave] = useState<string | null>(null);
  const subsDirtyRef = useRef(false);
  const workspaceDirtyRef = useRef(false);
  const globalDirtyRef = useRef(false);
  const globalBaseRef = useRef('');
  const [globalSaving, setGlobalSaving] = useState(false);
  const [globalDirty, setGlobalDirty] = useState(false);
  const [globalNotice, setGlobalNotice] = useState('');
  const [globalSaveError, setGlobalSaveError] = useState('');
  const [globalSaveIssue, setGlobalSaveIssue] = useState<GroupMatchSaveIssue | null>(null);
  const [confirmDiscardGlobal, setConfirmDiscardGlobal] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [query, setQuery] = useState('');
  const [modeFilter, setModeFilter] = useState<'all' | 'sync' | 'aggregate'>('all');
  const [statusFilter, setStatusFilter] = useState<
    'all' | StatusCategory
  >('all');
  const globalRef = useRef(global);
  globalRef.current = global;
  const savedIdRef = useRef('');
  const [savedWorkspaceId, setSavedWorkspaceId] = useState('');
  const [backfill, setBackfill] = useState<{
    id: string;
    count: number;
    mode: string;
  } | null>(null);
  const [backfillBusy, setBackfillBusy] = useState(false);

  const reportDirty = useCallback(() => {
    const dirty = workspaceDirtyRef.current || globalDirtyRef.current;
    subsDirtyRef.current = dirty;
    onDirtyChange?.(dirty);
  }, [onDirtyChange]);

  const markDirty = useCallback(
    (dirty: boolean) => {
      workspaceDirtyRef.current = dirty;
      reportDirty();
    },
    [reportDirty],
  );

  useEffect(() => {
    if (!globalBaseRef.current) return;
    setGlobalSaveIssue(null);
    const dirty = JSON.stringify(global) !== globalBaseRef.current;
    setGlobalDirty(dirty);
    if (dirty !== globalDirtyRef.current) {
      globalDirtyRef.current = dirty;
      reportDirty();
    }
    if (dirty) {
      setGlobalNotice((current) => (current ? '' : current));
      setGlobalSaveError((current) => (current ? '' : current));
    }
  }, [global, reportDirty]);

  useEffect(() => {
    const beforeUnload = (event: BeforeUnloadEvent) => {
      if (!subsDirtyRef.current) return;
      event.preventDefault();
      event.returnValue = '';
    };
    window.addEventListener('beforeunload', beforeUnload);
    return () => window.removeEventListener('beforeunload', beforeUnload);
  }, []);

  const load = useCallback(async () => {
    try {
      const next = await api<GlobalResponse>('GET', '/playlist');
      if (!globalDirtyRef.current) {
        const nextGlobal: GlobalCfg = {
          merge_ttl_secs: next.merge_ttl_secs ?? GLOBAL_DEFAULT.merge_ttl_secs,
          merge_position: next.merge_position ?? GLOBAL_DEFAULT.merge_position,
          global_exclude: next.global_exclude ?? [],
          name_rules: editableRulesFromWire(next.name_rules),
          group_matches: (next.group_matches ?? []).map((rule) => ({
            ...rule,
            include: [...(rule.include ?? [])],
            exclude: [...(rule.exclude ?? [])],
            sources: [...(rule.sources ?? [])],
            groups: [...(rule.groups ?? [])],
          })),
          sync_enabled: next.sync_enabled ?? true,
          sync_schedule: next.sync_schedule ?? 'interval',
          sync_interval_secs: next.sync_interval_secs ?? 21600,
          sync_daily_times: next.sync_daily_times ?? ['03:30'],
          sync_allow_empty: next.sync_allow_empty ?? false,
          sync_warn_removal_ratio: next.sync_warn_removal_ratio ?? 0.2,
          sync_max_channels: next.sync_max_channels ?? 20000,
          sync_total_warn: next.sync_total_warn ?? 5000,
          sync_concurrency: next.sync_concurrency ?? 1,
          sync_fetch_timeout_secs: next.sync_fetch_timeout_secs ?? 25,
        };
        globalBaseRef.current = JSON.stringify(nextGlobal);
        globalDirtyRef.current = false;
        setGlobalDirty(false);
        if (nextGlobal.sync_interval_secs !== globalRef.current.sync_interval_secs) {
          setIntervalUnit(intervalUnitOf(nextGlobal.sync_interval_secs));
        }
        setGlobal(nextGlobal);
        reportDirty();
      }
      setSources((next.sources ?? []).map((source) => ({ ...blankSource(), ...source })));
      const status = await api<{ sources: Status[] }>('GET', '/subs/status').catch(() => ({
        sources: [],
      }));
      setStatuses(Object.fromEntries((status.sources ?? []).map((item) => [item.id, item])));
      // 同步分组不自动授权。统计未授权给受限用户的数量，只做提示。
      const [users, options] = await Promise.all([
        api<{ users: { role: string; allowed_group_ids: string[] }[] }>('GET', '/users').catch(
          () => ({ users: [] }),
        ),
        api<{ groups: ExistingGroup[] }>('GET', '/users/channel-options').catch(() => ({
          groups: [],
        })),
      ]);
      const restricted = (users.users ?? []).filter((user) => user.role !== 'admin');
      // 空授权列表表示可见全部分组，不需要再提示未授权。
      const seesAllGroups = restricted.some(
        (user) => (user.allowed_group_ids ?? []).length === 0,
      );
      if (restricted.length === 0 || seesAllGroups) {
        setUnauthorizedSync(0);
      } else {
        const granted = new Set(restricted.flatMap((user) => user.allowed_group_ids ?? []));
        setUnauthorizedSync(
          (options.groups ?? []).filter((group) => group.origin === 'sync' && !granted.has(group.id))
            .length,
        );
      }
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setLoading(false);
    }
  }, [err, reportDirty]);

  const loadGroups = useCallback(async () => {
    try {
      const config = await api<{ groups?: ExistingGroup[] }>('GET', '/config');
      setAllGroups(config.groups ?? []);
    } catch {
      // 分组列表只用于并入选择器；读取失败不影响编辑。
    }
  }, []);

  const runBackfill = async () => {
    if (!backfill) return;
    setBackfillBusy(true);
    try {
      const result = await api<{ updated: number }>(
        'POST',
        `/subs/${backfill.id}/backfill-mode`,
      );
      ok(`已回填 ${result.updated} 个频道`);
      setBackfill(null);
      await load();
      await loadGroups();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBackfillBusy(false);
    }
  };

  useEffect(() => {
    void load();
    void loadGroups();
  }, [load, loadGroups]);

  // 同步状态轮询：托管源在后台跑，页面需要看到进度。
  useEffect(() => {
    const timer = window.setInterval(() => {
      void api<{ sources: Status[] }>('GET', '/subs/status')
        .then((status) =>
          setStatuses(Object.fromEntries((status.sources ?? []).map((item) => [item.id, item]))),
        )
        .catch(() => undefined);
    }, 5000);
    return () => window.clearInterval(timer);
  }, []);

  const saveGlobal = async () => {
    if (globalSaving) return;
    if (global.sync_schedule === 'daily' && cleanDailyTimes(global.sync_daily_times).length === 0) {
      const message = '每天定时至少需要一个时间点';
      setGlobalSaveError(message);
      err(message);
      return;
    }
    const ruleError = firstNameRuleError(global.name_rules, '全局名称规则');
    if (ruleError) {
      setGlobalSaveError(ruleError);
      err(ruleError);
      return;
    }
    const matchError = groupMatchError(global.group_matches);
    if (matchError) {
      setGlobalSaveError(matchError);
      err(matchError);
      return;
    }
    const nameRules: NameRule[] = wireRulesFromEditable(global.name_rules);
    const submittedJson = JSON.stringify(global);
    setGlobalSaveError('');
    setGlobalSaving(true);
    try {
      await api('PUT', '/playlist/settings', {
        ...global,
        name_rules: nameRules,
        sync_daily_times: cleanDailyTimes(global.sync_daily_times),
      });
      const unchanged = JSON.stringify(globalRef.current) === submittedJson;
      if (unchanged) {
        globalBaseRef.current = submittedJson;
        globalDirtyRef.current = false;
        setGlobalDirty(false);
        reportDirty();
        ok('全局设置已保存');
      } else {
        ok('全局设置已保存，新的修改仍为草稿');
      }
      setGlobalNotice(
        unchanged
          ? '已保存，受影响源将自动同步。'
          : '已保存，受影响源将自动同步。保存期间的新修改仍为草稿。',
      );
      setGlobalSaveIssue(null);
      clearSnapshots();
      await load();
      await loadGroups();
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setGlobalNotice('');
      setGlobalSaveError(message);
      if (error instanceof ApiError && error.code === 'group_match_invalid') {
        setGlobalSaveIssue({
          ruleIndex: error.ruleIndex,
          field: error.field,
          patternIndex: error.patternIndex,
          message,
        });
      } else {
        setGlobalSaveIssue(null);
      }
      err(message);
    } finally {
      setGlobalSaving(false);
    }
  };

  /** 放弃未保存的全局设置，回到上次保存或加载时的草稿。 */
  const discardGlobal = () => {
    const base = globalBaseRef.current;
    if (!base) {
      void load();
      return;
    }
    try {
      const parsed = JSON.parse(base) as GlobalCfg;
      globalDirtyRef.current = false;
      setGlobalDirty(false);
      setIntervalUnit(intervalUnitOf(parsed.sync_interval_secs));
      setGlobal(parsed);
      setGlobalSaveIssue(null);
      setGlobalSaveError('');
      setGlobalNotice('');
      reportDirty();
    } catch {
      void load();
    }
  };

  const refresh = async () => {
    if (loading || refreshing) return;
    setRefreshing(true);
    try {
      await load();
    } finally {
      setRefreshing(false);
    }
  };

  // Ctrl/Cmd+S：列表页保存全局设置；工作台由 SourceWorkspace 自己处理。
  const saveGlobalRef = useRef<() => boolean>(() => false);
  saveGlobalRef.current = () => {
    if (routeRef.current.kind !== 'list' || !globalDirtyRef.current || globalSaving) {
      return false;
    }
    void saveGlobal();
    return true;
  };
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (
        !(event.metaKey || event.ctrlKey) ||
        event.shiftKey ||
        event.altKey ||
        event.key.toLowerCase() !== 's'
      ) {
        return;
      }
      if (saveGlobalRef.current()) event.preventDefault();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const goHash = (hash: string, replace = false) => {
    if (replace) window.history.replaceState(null, '', hash);
    else window.history.pushState(null, '', hash);
    setRoute(routeFromHash(hash));
  };

  const openSource = (source?: Source) => {
    const hash = source?.id
      ? `#/subs/${encodeURIComponent(source.id)}`
      : '#/subs/new/basic';
    if (subsDirtyRef.current) {
      setPendingLeave(hash);
      return;
    }
    savedIdRef.current = '';
    setSavedWorkspaceId('');
    window.history.pushState(null, '', hash);
    setRoute(routeFromHash(hash));
    setWorkspaceKey((current) => current + 1);
  };

  const closeWorkspace = () => {
    if (subsDirtyRef.current) {
      setPendingLeave('#/subs');
      return;
    }
    goHash('#/subs');
  };

  const changeWorkspaceTab = (tab: WorkspaceTab) => {
    const current = routeRef.current;
    if (current.kind === 'list') return;
    const id = current.kind === 'edit' ? current.id : savedIdRef.current;
    const hash = id
      ? `#/subs/${encodeURIComponent(id)}/${tab}`
      : `#/subs/new/${tab}`;
    window.history.replaceState(null, '', hash);
    setRoute({ ...current, tab });
  };

  const handleSavedId = (id: string) => {
    savedIdRef.current = id;
    setSavedWorkspaceId(id);
    const current = routeRef.current;
    if (current.kind === 'new') {
      window.history.replaceState(
        null,
        '',
        `#/subs/${encodeURIComponent(id)}/${current.tab}`,
      );
    }
  };

  useEffect(() => {
    const onHash = (event: HashChangeEvent) => {
      const nextHash = new URL(event.newURL).hash || '#/subs';
      const section = nextHash.replace(/^#\/?/, '').split('?')[0].split('/')[0];
      // 离开 subs 分区由 Shell 统一拦截。
      if (section !== 'subs') return;
      const next = routeFromHash(nextHash);
      const current = routeRef.current;
      const sameSource =
        current.kind === next.kind &&
        (current.kind !== 'edit' ||
          (next.kind === 'edit' && current.id === next.id));
      if (sameSource) {
        setRoute(next);
        return;
      }
      if (subsDirtyRef.current) {
        const oldHash = event.oldURL ? new URL(event.oldURL).hash : '#/subs';
        window.history.pushState(null, '', oldHash || '#/subs');
        setPendingLeave(nextHash);
        return;
      }
      setRoute(next);
      if (next.kind !== 'list') setWorkspaceKey((value) => value + 1);
    };
    window.addEventListener('hashchange', onHash);
    return () => window.removeEventListener('hashchange', onHash);
  }, []);

  useEffect(() => {
    const home = () => {
      if (routeRef.current.kind !== 'list') closeWorkspace();
    };
    window.addEventListener('tv-buddy:subs-home', home);
    return () => window.removeEventListener('tv-buddy:subs-home', home);
  }, []);

  const triggerSync = async (id: string) => {
    try {
      await api('POST', '/subs/sync', { id });
      // 后端已把源加入队列。先本地标记，避免等下一次轮询才显示。
      setStatuses((current) => {
        const status = current[id];
        return status ? { ...current, [id]: { ...status, queued: true } } : current;
      });
      ok('已排入同步队列');
      window.setTimeout(() => void load(), 1200);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** 工作台保存。错误抛给工作台处理；成功返回后端保存后的源。 */
  const persistSource = async (
    source: Source,
    options: { thenSync: boolean; keepContent: boolean | null },
  ): Promise<Source> => {
    const wasSync = source.id
      ? sources.find((item) => item.id === source.id)?.mode === 'sync'
      : false;
    const query =
      options.keepContent === null
        ? ''
        : `?keep_content=${options.keepContent ? 1 : 0}`;
    const payload = cleanSource(source);
    let saved: Source;
    if (!source.id) {
      const result = await api<{ source: Source }>('POST', '/playlist/sources', payload);
      saved = result.source;
    } else {
      const result = await api<{ source: Source }>(
        'PUT',
        `/playlist/sources/${encodeURIComponent(source.id)}${query}`,
        payload,
      );
      saved = result.source;
    }
    await load();
    await loadGroups();
    if (saved.id && saved.mode === 'sync') {
      if (options.thenSync || (!wasSync && saved.enabled)) {
        await triggerSync(saved.id);
      }
    }
    return saved;
  };

  /** 启用/禁用是独立保存，不触发模式切换的二次确认与自动同步。 */
  const toggleEnabled = async (source: Source) => {
    if (toggling) return;
    setToggling(source.id);
    const next = { ...source, enabled: !source.enabled };
    // 开关先动，失败时再恢复，避免等待两次请求。
    setSources((current) =>
      current.map((item) => (item.id === source.id ? { ...item, enabled: next.enabled } : item)),
    );
    try {
      await api(
        'PUT',
        `/playlist/sources/${encodeURIComponent(source.id)}`,
        cleanSource(next),
      );
      ok(next.enabled ? '源已启用' : '源已禁用');
      await load();
    } catch (error) {
      setSources((current) =>
        current.map((item) =>
          item.id === source.id ? { ...item, enabled: source.enabled } : item,
        ),
      );
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setToggling('');
    }
  };

  /** 删除源后，服务端会从规则源范围移除该 id。草稿未保存时同步本地与基线。 */
  const pruneDeletedSource = (sourceId: string) => {
    const prune = (cfg: GlobalCfg): GlobalCfg => {
      let changed = false;
      const group_matches = cfg.group_matches.map((rule) => {
        if (!rule.sources.includes(sourceId)) return rule;
        changed = true;
        return { ...rule, sources: rule.sources.filter((id) => id !== sourceId) };
      });
      return changed ? { ...cfg, group_matches } : cfg;
    };
    const current = globalRef.current;
    const draft = prune(current);
    if (draft !== current) {
      globalRef.current = draft;
      setGlobal(draft);
    }
    if (globalBaseRef.current) {
      try {
        const parsed = JSON.parse(globalBaseRef.current) as GlobalCfg;
        const base = prune(parsed);
        if (base !== parsed) globalBaseRef.current = JSON.stringify(base);
      } catch {
        // 基线损坏时保留原值，等下次加载恢复。
      }
      const dirty = JSON.stringify(globalRef.current) !== globalBaseRef.current;
      setGlobalDirty(dirty);
      if (dirty !== globalDirtyRef.current) {
        globalDirtyRef.current = dirty;
        reportDirty();
      }
    }
  };

  const deleteSourceNow = async (source: Source) => {
    try {
      await api('DELETE', `/playlist/sources/${encodeURIComponent(source.id)}`);
      dropSnapshot(source.id);
      pruneDeletedSource(source.id);
      ok('源已删除，频道保留为本地频道');
      await load();
    } catch (error) {
      if (error instanceof ApiError && error.code === 'content_exists') {
        setPending({
          kind: 'delete',
          id: source.id,
          name: source.name,
          channels: statuses[source.id]?.channels ?? 0,
        });
        return;
      }
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const askDelete = async (source: Source) => {
    const refs = global.group_matches.filter((rule) => rule.sources.includes(source.id)).length;
    if (refs > 0) {
      setRuleDeleteConfirm(source);
      return;
    }
    await deleteSourceNow(source);
  };

  const resolveDelete = async (toManual: boolean) => {
    if (!pending || pending.kind !== 'delete') return;
    try {
      await api(
        'DELETE',
        `/playlist/sources/${encodeURIComponent(pending.id)}?keep_content=${toManual ? 1 : 0}`,
      );
      ok(toManual ? '源已删除，频道转为本地频道' : '源与频道已删除');
      dropSnapshot(pending.id);
      pruneDeletedSource(pending.id);
      setPending(null);
      await load();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const totalSyncChannels = sources.reduce(
    (sum, source) =>
      source.mode === 'sync' ? sum + (statuses[source.id]?.channels ?? 0) : sum,
    0,
  );

  const sourceRows = useMemo(
    () =>
      sources.map((source) => {
        const status = statuses[source.id];
        const view = statusView(status, global.sync_warn_removal_ratio);
        return { source, status, view, category: statusCategory(view) };
      }),
    [sources, statuses, global.sync_warn_removal_ratio],
  );

  const categoryCounts = useMemo(() => {
    const counts: Record<StatusCategory, number> = {
      ok: 0,
      running: 0,
      attention: 0,
      idle: 0,
    };
    for (const row of sourceRows) counts[row.category] += 1;
    return counts;
  }, [sourceRows]);

  const filtering = query.trim() !== '' || modeFilter !== 'all' || statusFilter !== 'all';
  const filteredRows = useMemo(() => {
    const keyword = query.trim().toLowerCase();
    return sourceRows.filter(({ source, category }) => {
      if (modeFilter !== 'all' && source.mode !== modeFilter) return false;
      if (statusFilter !== 'all' && category !== statusFilter) return false;
      if (!keyword) return true;
      return `${source.name} ${source.url} ${source.id}`.toLowerCase().includes(keyword);
    });
  }, [sourceRows, modeFilter, statusFilter, query]);

  const clearFilters = () => {
    setQuery('');
    setModeFilter('all');
    setStatusFilter('all');
  };

  if (route.kind !== 'list') {
    const initial =
      route.kind === 'new'
        ? blankSource()
        : sources.find((source) => source.id === route.id);
    const workspaceId =
      route.kind === 'edit' ? route.id : savedWorkspaceId;
    const backfillCount =
      workspaceId ? statuses[workspaceId]?.backfill_count ?? 0 : 0;
    return (
      <>
        {loading ? (
          <Loading text="读取订阅源…" />
        ) : !initial ? (
          <Empty
            text="订阅源不存在或已删除。"
            action={<button onClick={() => goHash('#/subs')}>返回列表</button>}
          />
        ) : (
          <SourceWorkspace
            key={workspaceKey}
            initialSource={initial}
            isNew={route.kind === 'new'}
            initialTab={route.tab}
            existingGroups={allGroups.map(({ id, name }) => ({ id, name }))}
            backfillCount={backfillCount}
            globalDailyTimes={global.sync_daily_times}
            matchRuleRefs={
              global.group_matches.filter(
                (rule) =>
                  rule.enabled &&
                  (rule.source_scope === 'all' || rule.sources.includes(initial.id)),
              ).length
            }
            onTabChange={changeWorkspaceTab}
            onClose={closeWorkspace}
            onSave={persistSource}
            onSavedId={handleSavedId}
            onBackfill={(id, count, mode) => setBackfill({ id, count, mode })}
            onDirtyChange={markDirty}
          />
        )}
        {backfill ? (
          <Confirm
            title="按源默认回填工作模式"
            text={`将把 ${backfill.count} 个未设置模式的同步频道改为「${backfillModeText(
              backfill.mode,
            )}」。管理员手动设置过的频道不变。`}
            confirmText="回填"
            tone="primary"
            busy={backfillBusy}
            onCancel={() => setBackfill(null)}
            onConfirm={() => void runBackfill()}
          />
        ) : null}
        {pendingLeave ? (
          <Confirm
            title="离开订阅源编辑？"
            text="当前有未保存的修改。离开后这些修改会丢失。"
            confirmText="放弃修改并离开"
            onCancel={() => setPendingLeave(null)}
            onConfirm={() => {
              const target = pendingLeave;
              workspaceDirtyRef.current = false;
              globalDirtyRef.current = false;
              globalBaseRef.current = '';
              setGlobalDirty(false);
              setGlobalSaveError('');
              markDirty(false);
              setPendingLeave(null);
              window.history.pushState(null, '', target);
              setRoute(routeFromHash(target));
              if (routeFromHash(target).kind !== 'list') {
                setWorkspaceKey((value) => value + 1);
              }
              void load();
            }}
          />
        ) : null}
        {node}
      </>
    );
  }

  const intervalFactor = intervalFactorOf(intervalUnit);

  return (
    <>
      <PageHead
        icon="subs"
        title="订阅源"
        sub="聚合源在播放时读取上游；托管源把频道同步到本地，可分组、授权与设置节目单。"
        help="聚合：每次播放时读取源，不保存频道。托管：频道保存在本地，可以分组、授权、设置节目单。"
      >
        <button
          className="ghost"
          title="重新读取订阅源列表与同步状态"
          disabled={loading || refreshing}
          onClick={() => void refresh()}
        >
          <Icon name="refresh" size={14} />
          {refreshing ? '刷新中…' : '刷新'}
        </button>
        <button
          className="ghost"
          title="导入订阅源配置档案"
          disabled={loading}
          onClick={() => setProfileImportOpen(true)}
        >
          <Icon name="upload" size={14} />
          导入
        </button>
        <button
          className="ghost"
          title={sources.length === 0 ? '还没有可导出的订阅源' : '选择订阅源并导出配置档案'}
          disabled={loading || sources.length === 0}
          onClick={() => setProfileExportOpen(true)}
        >
          <Icon name="download" size={14} />
          导出
        </button>
        <button title="添加一个订阅源" disabled={loading} onClick={() => openSource()}>
          <Icon name="plus" size={14} />
          添加源
        </button>
      </PageHead>

      {loading ? (
        <Loading text="读取订阅源…" />
      ) : (
        <>
          {unauthorizedSync > 0 ? (
            <div className="msg warn">
              有 {unauthorizedSync} 个托管分组还没有授权给普通用户。请到「用户与设备」页勾选。
            </div>
          ) : null}
          {global.sync_total_warn > 0 && totalSyncChannels > global.sync_total_warn ? (
            <div className="msg warn">
              托管频道共 {totalSyncChannels} 条，超过建议上限 {global.sync_total_warn} 条。清单太大时，保存配置会变慢。
            </div>
          ) : null}

          <Card
            title="源列表"
            note={sources.length > 0 ? '状态每 5 秒刷新；启用开关即时保存。' : undefined}
          >
            {sources.length === 0 ? (
              <Empty
                icon="subs"
                text="还没有订阅源。添加后可以聚合读取，或托管到本地管理。"
                action={
                  <button onClick={() => openSource()}>
                    <Icon name="plus" size={14} />
                    添加第一个源
                  </button>
                }
              />
            ) : (
              <>
                <div className="filter-bar subs-filter-bar">
                  <input
                    type="search"
                    className="search"
                    aria-label="搜索订阅源"
                    title="按名称、地址或 ID 搜索"
                    placeholder="搜索名称、地址或 ID"
                    value={query}
                    onChange={(event) => setQuery(event.target.value)}
                  />
                  <Select
                    ariaLabel="按处理方式筛选"
                    value={modeFilter}
                    options={[
                      { value: 'all', label: '全部方式' },
                      { value: 'sync', label: '托管' },
                      { value: 'aggregate', label: '聚合' },
                    ]}
                    onChange={(next) =>
                      setModeFilter(next as 'all' | 'sync' | 'aggregate')
                    }
                    width={132}
                  />
                  <Select
                    ariaLabel="按状态筛选"
                    value={statusFilter}
                    options={[
                      { value: 'all', label: `全部状态（${sources.length}）` },
                      { value: 'attention', label: `需关注（${categoryCounts.attention}）` },
                      { value: 'running', label: `同步中 / 排队（${categoryCounts.running}）` },
                      { value: 'ok', label: `正常（${categoryCounts.ok}）` },
                      { value: 'idle', label: `未同步（${categoryCounts.idle}）` },
                    ]}
                    onChange={(next) =>
                      setStatusFilter(next as 'all' | StatusCategory)
                    }
                    width={190}
                  />
                  {filtering ? (
                    <button
                      className="ghost"
                      title="清除搜索与筛选条件"
                      onClick={clearFilters}
                    >
                      <Icon name="close" size={14} />
                      清除筛选
                    </button>
                  ) : null}
                  <span className="muted filter-count" aria-live="polite">
                    {filtering
                      ? `显示 ${filteredRows.length} / ${sources.length} 个源`
                      : `共 ${sources.length} 个源`}
                  </span>
                </div>

                {filteredRows.length === 0 ? (
                  <Empty
                    icon="search"
                    text="没有符合当前筛选条件的订阅源。"
                    action={
                      <button className="ghost" onClick={clearFilters}>
                        清除筛选
                      </button>
                    }
                  />
                ) : (
                  <div className="table-wrap">
                    <table className="table source-table">
                      <thead>
                        <tr>
                          <th scope="col">启用</th>
                          <th scope="col">订阅源</th>
                          <th scope="col" className="right">频道 / 分组</th>
                          <th scope="col">最近同步</th>
                          <th scope="col">状态</th>
                          <th scope="col" className="right">操作</th>
                        </tr>
                      </thead>
                      <tbody>
                        {filteredRows.map(({ source, status, view }) => {
                          const name = source.name || source.id;
                          const lastSuccess = status
                            ? status.last_sync || status.last_ok
                            : 0;
                          return (
                            <tr key={source.id}>
                              <td className="source-enable">
                                <Switch
                                  checked={source.enabled}
                                  disabled={toggling === source.id}
                                  label={`${source.enabled ? '停用' : '启用'}订阅源 ${name}`}
                                  onChange={() => void toggleEnabled(source)}
                                />
                              </td>
                              <td className="source-main">
                                <div className="source-title">
                                  <strong title={name}>{name}</strong>
                                  {sourceModeBadge(source)}
                                </div>
                                <div className="source-url mono" title={source.url}>
                                  {source.url}
                                </div>
                              </td>
                              <td
                                className="right source-counts"
                                data-label="频道 / 分组"
                                title={
                                  source.mode === 'sync'
                                    ? `托管频道 ${status?.channels ?? 0} 个 · 分组 ${status?.groups ?? 0} 个`
                                    : undefined
                                }
                              >
                                {source.mode === 'sync' ? (
                                  <span className="source-count-pair">
                                    <strong>{status?.channels ?? 0}</strong>
                                    <span className="muted"> / {status?.groups ?? 0}</span>
                                  </span>
                                ) : (
                                  <span className="muted">—</span>
                                )}
                              </td>
                              <td className="source-last" data-label="最近同步">
                                {lastSuccess > 0 ? (
                                  <span title={when(lastSuccess)}>{ago(lastSuccess)}</span>
                                ) : (
                                  <span className="muted">—</span>
                                )}
                              </td>
                              <td data-label="状态">
                                {view ? (
                                  <div className="source-status">
                                    <HoverTip text={view.hint}>
                                      <Badge tone={view.tone}>{view.label}</Badge>
                                    </HoverTip>
                                    {view.note ? (
                                      <span
                                        className={`source-status-note ${
                                          view.tone === 'danger' ? 'danger-text' : 'muted'
                                        }`}
                                        title={view.note}
                                      >
                                        {view.note}
                                      </span>
                                    ) : null}
                                  </div>
                                ) : (
                                  <span className="muted">—</span>
                                )}
                              </td>
                              <td className="right source-actions">
                                <div className="source-action-group">
                                  {source.mode === 'sync' ? (
                                    <button
                                      className="ghost"
                                      title="马上同步这个源；已有任务在运行时排队等待"
                                      aria-label={`立即同步 ${name}`}
                                      disabled={status?.syncing || status?.queued}
                                      onClick={() => void triggerSync(source.id)}
                                    >
                                      {status?.syncing
                                        ? '同步中…'
                                        : status?.queued
                                          ? '排队中…'
                                          : '立即同步'}
                                    </button>
                                  ) : null}
                                  <button
                                    className="ghost"
                                    title="编辑订阅源"
                                    aria-label={`编辑 ${name}`}
                                    onClick={() => openSource(source)}
                                  >
                                    编辑
                                  </button>
                                  <button
                                    className="ghost danger-text"
                                    title="删除订阅源"
                                    aria-label={`删除 ${name}`}
                                    onClick={() => void askDelete(source)}
                                  >
                                    删除
                                  </button>
                                </div>
                              </td>
                            </tr>
                          );
                        })}
                      </tbody>
                    </table>
                  </div>
                )}
              </>
            )}
          </Card>

          <div className="subs-global">
            <div className="subs-global-head">
              <div>
                <h2>全局设置</h2>
                <span className="muted">聚合与托管共用的抓取参数和全局规则。</span>
              </div>
              {globalDirty ? <Badge tone="warn">未保存</Badge> : null}
            </div>
            {globalNotice ? (
              <p className="hint" role="status">
                {globalNotice}
              </p>
            ) : null}
            {globalSaveError ? (
              <p className="msg danger" role="alert">
                {globalSaveError}
              </p>
            ) : null}

            <Card title="同步与抓取" note="新建托管源默认继承这些参数。">
              <div className="form-grid four">
                <label>
                  聚合缓存（秒）
                  <Tip text="这段时间内重复读取源时，直接使用上次结果。" />
                  <NumberBox
                    value={global.merge_ttl_secs}
                    onChange={(next) =>
                      setGlobal({ ...global, merge_ttl_secs: Number(next) || 300 })
                    }
                  />
                </label>
                <Field label="合并位置" tip="聚合内容放在每个用户订阅的哪一端。">
                  <Select
                    ariaLabel="合并位置"
                    value={global.merge_position}
                    options={[
                      { value: 'bottom', label: '底部', desc: '放在订阅末尾。' },
                      { value: 'top', label: '顶部', desc: '放在订阅开头。' },
                    ]}
                    onChange={(next) => setGlobal({ ...global, merge_position: next })}
                    compact
                  />
                </Field>
                <label className="check form-check">
                  <input
                    type="checkbox"
                    checked={global.sync_enabled}
                    onChange={(event) =>
                      setGlobal({ ...global, sync_enabled: event.target.checked })
                    }
                  />
                  <span>
                    自动同步
                    <Tip text="关闭后，托管源不会按计划自动同步。你仍可在列表里手动同步。" />
                  </span>
                </label>
              </div>
              <div className="form-grid four">
                <Field label="默认调度" tip="新建托管源默认使用的同步时间。">
                  <Select
                    ariaLabel="默认调度"
                    value={global.sync_schedule}
                    options={[
                      { value: 'interval', label: '按间隔', desc: '每隔一段时间同步一次。' },
                      { value: 'daily', label: '每天定时', desc: '每天在固定时间同步一次。' },
                    ]}
                    onChange={(next) => setGlobal({ ...global, sync_schedule: next })}
                    compact
                  />
                </Field>
                {global.sync_schedule === 'daily' ? (
                  <Field
                    className="span-all"
                    label="默认每天时间"
                    tip="每天执行同步的时间；可添加多个。"
                  >
                    <DailyTimesInput
                      value={global.sync_daily_times}
                      onChange={(next) => setGlobal({ ...global, sync_daily_times: next })}
                      ariaLabel="默认每天时间"
                      emptyHint="至少添加一个时间点。"
                    />
                  </Field>
                ) : (
                  <Field
                    label="默认间隔"
                    tip="两次同步之间等待的时间。最短 5 分钟，最长 30 天。"
                  >
                    <div className="interval-field">
                      <NumberInput
                        ariaLabel="默认间隔数值"
                        min={INTERVAL_MIN_SECS / intervalFactor}
                        max={INTERVAL_MAX_SECS / intervalFactor}
                        value={intervalValueOf(global.sync_interval_secs, intervalUnit)}
                        onChange={(next) =>
                          setGlobal({
                            ...global,
                            sync_interval_secs: Math.min(
                              INTERVAL_MAX_SECS,
                              Math.max(
                                INTERVAL_MIN_SECS,
                                Math.round(next * intervalFactor),
                              ),
                            ),
                          })
                        }
                      />
                      <Select
                        ariaLabel="默认间隔单位"
                        title="间隔单位"
                        value={intervalUnit}
                        options={INTERVAL_UNITS.map((item) => ({
                          value: item.value,
                          label: item.label,
                        }))}
                        onChange={(next) => setIntervalUnit(next as IntervalUnit)}
                        width={88}
                      />
                    </div>
                  </Field>
                )}
              </div>
              <div className="form-grid four">
                <label>
                  单源频道上限
                  <Tip text="一个托管源最多导入多少条频道。填 0 表示不限。" />
                  <NumberBox
                    min={0}
                    value={global.sync_max_channels}
                    onChange={(next) =>
                      setGlobal({ ...global, sync_max_channels: Number(next) || 0 })
                    }
                  />
                </label>
                <label>
                  总频道提醒上限
                  <Tip text="托管频道总数超过这个值时给出提醒。填 0 表示不提醒。" />
                  <NumberBox
                    min={0}
                    value={global.sync_total_warn}
                    onChange={(next) =>
                      setGlobal({ ...global, sync_total_warn: Number(next) || 0 })
                    }
                  />
                </label>
                <label>
                  同步并发数
                  <Tip text="同时抓取多少个托管源。范围 1–16；并发越高，抓取越快，也越占用上游带宽。" />
                  <NumberBox
                    min={1}
                    max={16}
                    value={global.sync_concurrency}
                    onChange={(next) =>
                      setGlobal({ ...global, sync_concurrency: Number(next) || 1 })
                    }
                  />
                </label>
                <label>
                  同步抓取超时
                  <Tip text="单个托管源一次抓取的最长等待时间（秒）。范围 1–600。" />
                  <NumberBox
                    min={1}
                    max={600}
                    value={global.sync_fetch_timeout_secs}
                    onChange={(next) =>
                      setGlobal({
                        ...global,
                        sync_fetch_timeout_secs: Number(next) || 25,
                      })
                    }
                  />
                </label>
                <label>
                  缩水提醒比例
                  <Tip text="一次同步删除的频道超过这个比例时标黄。例如 0.2 表示 20%。" />
                  <NumberBox
                    min={0}
                    max={1}
                    step={0.05}
                    value={global.sync_warn_removal_ratio}
                    onChange={(next) =>
                      setGlobal({
                        ...global,
                        sync_warn_removal_ratio: Number(next) || 0,
                      })
                    }
                  />
                </label>
                <label className="check form-check">
                  <input
                    type="checkbox"
                    checked={global.sync_allow_empty}
                    onChange={(event) =>
                      setGlobal({ ...global, sync_allow_empty: event.target.checked })
                    }
                  />
                  <span>
                    允许空清单清空
                    <Tip text="开启后，源返回 0 条时会清空本地频道。关闭时保留原频道，只标记待确认。" />
                  </span>
                </label>
              </div>
            </Card>

            <Card
              title="全局规则"
              note="按顺序在所有源上生效；保存后自动同步受影响的托管源。"
            >
              <details className="name-rules-card global-name-rules">
                <summary>
                  全局改名规则 · {global.name_rules.length} 条
                  <Tip text="源级规则未命中时按顺序应用。频道级改名优先；只改显示名，不删除频道。" />
                </summary>
                <NameRuleEditor
                  scope="global"
                  rules={global.name_rules}
                  onChange={(rules) => setGlobal({ ...global, name_rules: rules })}
                />
              </details>
              <GroupMatchesEditor
                rules={global.group_matches}
                saveIssue={globalSaveIssue}
                onChange={(group_matches) => setGlobal({ ...global, group_matches })}
                groups={allGroups}
                sourceGroups={buildSourceGroups(allGroups)}
                sources={sources.map((source) => ({
                  id: source.id,
                  name: source.name || source.id,
                  enabled: source.enabled,
                  mode: source.mode,
                }))}
                onGroupsRefresh={loadGroups}
              />
              <div className="global-exclude">
                <PatternListEditor
                  label="全局排除"
                  hint="这些名字不会出现在聚合和同步结果里；支持 * 和 ?。"
                  value={global.global_exclude ?? []}
                  onChange={(global_exclude) => setGlobal({ ...global, global_exclude })}
                />
              </div>
            </Card>

            {globalDirty ? (
              <div className="save-bar" role="region" aria-label="未保存的全局设置">
                <div className="save-bar-text">
                  <Badge tone="warn">未保存</Badge>
                  <span>全局设置已修改，保存后对受影响的托管源生效。</span>
                </div>
                <div className="row">
                  <button
                    className="ghost"
                    disabled={globalSaving}
                    onClick={() => setConfirmDiscardGlobal(true)}
                  >
                    放弃修改
                  </button>
                  <button
                    disabled={globalSaving}
                    title="保存全部全局设置（Ctrl/Cmd+S）"
                    onClick={() => void saveGlobal()}
                  >
                    {globalSaving ? '保存中…' : '保存全局设置'}
                  </button>
                </div>
              </div>
            ) : null}
          </div>
        </>
      )}


      {confirmDiscardGlobal ? (
        <Confirm
          title="放弃未保存的全局设置修改？"
          text="将恢复到上次保存的设置。"
          confirmText="放弃修改"
          onCancel={() => setConfirmDiscardGlobal(false)}
          onConfirm={() => {
            setConfirmDiscardGlobal(false);
            discardGlobal();
          }}
        />
      ) : null}
      {pendingLeave ? (
        <Confirm
          title="离开全局设置？"
          text="当前有未保存的修改。离开后这些修改会丢失。"
          confirmText="放弃修改并离开"
          onCancel={() => setPendingLeave(null)}
          onConfirm={() => {
            const target = pendingLeave;
            workspaceDirtyRef.current = false;
            globalDirtyRef.current = false;
            globalBaseRef.current = '';
            setGlobalDirty(false);
            setGlobalSaveError('');
            markDirty(false);
            setPendingLeave(null);
            window.history.pushState(null, '', target);
            setRoute(routeFromHash(target));
            if (routeFromHash(target).kind !== 'list') {
              setWorkspaceKey((value) => value + 1);
            }
            void load();
          }}
        />
      ) : null}
      {ruleDeleteConfirm ? (
        <Confirm
          title="删除订阅源？"
          text={`有 ${
            global.group_matches.filter((rule) => rule.sources.includes(ruleDeleteConfirm.id)).length
          } 条全局频道匹配规则引用这个源。删除源后，系统从这些规则的源范围中移除这个源。确认删除「${ruleDeleteConfirm.name || ruleDeleteConfirm.id}」？`}
          confirmText="删除源"
          onCancel={() => setRuleDeleteConfirm(null)}
          onConfirm={() => {
            const source = ruleDeleteConfirm;
            setRuleDeleteConfirm(null);
            if (source) void deleteSourceNow(source);
          }}
        />
      ) : null}
      {pending && (
        <Modal
          title="这个源已有内容"
          onClose={() => setPending(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setPending(null)}>
                取消
              </button>
              <button
                className="ghost"
                onClick={() => void resolveDelete(true)}
              >
                保留为本地频道
              </button>
              <button onClick={() => void resolveDelete(false)}>一并删除</button>
            </>
          }
        >
          <p>
            「{pending.name}」已有 {pending.channels} 个频道。
          </p>
          <p className="muted">保留为本地频道：频道和分组都保留，只是不再跟随源。</p>
          <p className="muted">一并删除：删除这个源创建的分组和频道。</p>
          {global.group_matches.some((rule) => rule.sources.includes(pending.id)) ? (
            <p className="muted">
              有 {global.group_matches.filter((rule) => rule.sources.includes(pending.id)).length}{' '}
              条全局频道匹配规则引用这个源。删除源后，系统从这些规则的源范围中移除这个源。
            </p>
          ) : null}
        </Modal>
      )}

      {backfill && (
        <Confirm
          title="按源默认回填工作模式"
          text={`将把 ${backfill.count} 个未设置模式的同步频道改为「${backfillModeText(
            backfill.mode,
          )}」。管理员手动设置过的频道不变。`}
          confirmText="回填"
          tone="primary"
          busy={backfillBusy}
          onCancel={() => setBackfill(null)}
          onConfirm={() => void runBackfill()}
        />
      )}

      {profileExportOpen ? (
        <SourceExportDialog
          sources={sources}
          onClose={() => setProfileExportOpen(false)}
          onExported={(count) => ok(`已导出 ${count} 个订阅源`)}
          onError={(message) => err(message)}
        />
      ) : null}

      {profileImportOpen ? (
        <SourceImportWizard
          groups={allGroups}
          globalDirty={globalDirty}
          onClose={() => setProfileImportOpen(false)}
          onImported={(appliedProfile) => {
            if (appliedProfile) {
              globalDirtyRef.current = false;
              globalBaseRef.current = '';
              setGlobalDirty(false);
              setGlobalSaveError('');
              setGlobalNotice('');
              setGlobalSaveIssue(null);
              reportDirty();
            }
            void (async () => {
              await load();
              await loadGroups();
              ok('订阅源配置已导入');
            })();
          }}
        />
      ) : null}

      {node}
    </>
  );
}
