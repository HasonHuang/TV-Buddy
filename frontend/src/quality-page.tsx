/** 质量校验页：概览、规则、结果与来源。
 *
 * 契约见 `docs/design/16-quality-admission-system.md` §8–§9。
 * 结果页与来源页在后续任务补齐筛选与操作，这里先给出可读视图。
 */

import { useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';

import {
  api,
  cancelQuality,
  copyText,
  deleteQualitySource,
  disableQualitySource,
  enableQualitySource,
  fetchPlaylistSources,
  fetchQualityExemptions,
  fetchQualityResults,
  fetchQualitySources,
  fetchQualityStatus,
  previewQualitySchedule,
  putConfig,
  runQuality,
  syncPlaylistSource,
  updatePlaylistSource,
  type PlaylistSourceConfig,
  type QualityResult,
  type QualityRun,
  type QualityRunRequest,
  type QualitySource,
  type QualityStatus,
} from './api';
import { Icon } from './icons';
import { DailyTimesInput } from './daily-times';
import { qualityScheduleText } from './quality-display-core.js';
import { sha256Hex } from './sha256';
import { BypassCacheOption, manualRunMessage } from './quality-manual';
import {
  CUSTOM_RESOLUTION,
  PRESET_RESOLUTION_VALUES,
  RESOLUTION_OPTIONS,
  recommendedMinSpeed,
} from './quality-resolution.js';
import {
  appliedLimitValues,
  formatSampleSize,
  QUALITY_LIMIT_MAX_SECS,
  QUALITY_SAMPLE_BUFFER_SECS,
  qualityLimitAdvice,
} from './quality-limits.js';
import {
  Badge,
  Card,
  Confirm,
  Empty,
  Field,
  Loading,
  Modal,
  NumberInput,
  PageHead,
  Select,
  Switch,
  useToast,
} from './ui';

type Tab = 'overview' | 'rules' | 'results' | 'sources';
type RulesFocus = 'cache';
type Cfg = Record<string, unknown>;

const TABS: [Tab, string][] = [
  ['overview', '概览'],
  ['rules', '规则'],
  ['results', '结果'],
  ['sources', '来源'],
];

const ACTION_LABEL: Record<string, string> = {
  admitted: '准入',
  rejected: '拒绝',
  removed: '移出',
  kept: '保留',
  hidden: '失败隐藏',
  source_removed: '源移除',
  held: '暂停准入',
  removal_paused: '暂停移出',
  skipped: '跳过',
};

const PAUSE_LABEL: Record<string, string> = {
  guard: '安全阀已暂停',
  budget: '本轮门控时限用尽',
  probe_error: '地址变化探测错误，本轮已暂停',
  cancelled: '本轮同步已中止',
};

/** 场景预设只覆盖运行参数。不改判定阈值、调度与安全阀。 */
type QualityPreset = {
  id: string;
  label: string;
  desc: string;
  values: Record<string, string | number | boolean>;
};

/** 预设的公共运行参数。各场景只覆盖差异项；不改工作线程、缓存与队列开关。 */
function presetValues(
  overrides: Record<string, string | number | boolean>,
): Record<string, string | number | boolean> {
  return {
    'quality.budget_mb_per_run': 0,
    'quality.gate_time_budget_secs': 0,
    'quality.max_channels_per_run': 0,
    'quality.ffprobe': false,
    'quality.ffprobe_timeout_secs': 5,
    'quality.probe_concurrency': 1,
    'quality.max_ffprobe_per_run': 32,
    'quality.ffprobe_min_speed_mib': 0.5,
    'quality.ffprobe_sample_kb': 512,
    ...overrides,
  };
}

const QUALITY_PRESETS: QualityPreset[] = [
  {
    id: 'reachability',
    label: '轻量连通巡检',
    desc: '只检查能否连接。流量最低。适合首次观察或低配服务器。',
    values: presetValues({
      'quality.probe_mode': 'reachability',
      'quality.timeout_secs': 10,
      'quality.speed_timeout_secs': 10,
      'quality.concurrency': 4,
      'quality.sample_bytes_kb': 512,
      'quality.sample_secs': 1,
      'quality.sample_segments': 1,
    }),
  },
  {
    id: 'playlist',
    label: '日常清单巡检',
    desc: '读取清单与首个切片。能发现坏清单。适合日常巡检。',
    values: presetValues({
      'quality.probe_mode': 'playlist',
      'quality.timeout_secs': 10,
      'quality.speed_timeout_secs': 10,
      'quality.concurrency': 4,
      'quality.sample_bytes_kb': 1024,
      'quality.sample_secs': 1.5,
      'quality.sample_segments': 1,
    }),
  },
  {
    id: 'speed',
    label: '测速筛查',
    desc: '下载样本并测速。从最新切片开始顺序采样 3 个切片，每段最多 5 秒。按速率筛选频道时使用。',
    values: presetValues({
      'quality.probe_mode': 'speed',
      'quality.timeout_secs': 20,
      'quality.speed_timeout_secs': 10,
      'quality.concurrency': 4,
      'quality.sample_bytes_kb': 8192,
      'quality.sample_secs': 5,
      'quality.sample_segments': 3,
    }),
  },
  {
    id: 'balanced-speed',
    label: '均衡测速',
    desc: '从最新切片开始顺序采样 3 个切片，每段最多 6 秒。平衡检测时长与测速准确度，适合日常定时检测。',
    values: presetValues({
      'quality.probe_mode': 'speed',
      'quality.timeout_secs': 23,
      'quality.speed_timeout_secs': 11,
      'quality.concurrency': 4,
      'quality.sample_bytes_kb': 16384,
      'quality.sample_secs': 6,
      'quality.sample_segments': 3,
    }),
  },
  {
    id: 'accurate-speed',
    label: '精准测速',
    desc: '从最新切片开始顺序采样 3 个切片，每段最多 8 秒。字节上限更高，单段读取更长，减少首包与突发影响。适合需要准确速率的场景。',
    values: presetValues({
      'quality.probe_mode': 'speed',
      'quality.timeout_secs': 29,
      'quality.speed_timeout_secs': 13,
      'quality.concurrency': 3,
      'quality.sample_bytes_kb': 16384,
      'quality.sample_secs': 8,
      'quality.sample_segments': 3,
    }),
  },
  {
    id: 'full',
    label: '完整画质',
    desc: '先测速，再用 ffprobe 识别分辨率。从最新切片开始顺序采样 3 个切片，每段最多 5 秒。',
    values: presetValues({
      'quality.probe_mode': 'full',
      'quality.timeout_secs': 25,
      'quality.speed_timeout_secs': 10,
      'quality.concurrency': 3,
      'quality.sample_bytes_kb': 8192,
      'quality.sample_secs': 5,
      'quality.sample_segments': 3,
      'quality.ffprobe': true,
      'quality.probe_concurrency': 1,
      'quality.max_ffprobe_per_run': 0,
    }),
  },
  {
    id: 'full-balanced-speed',
    label: '完整画质均衡测速',
    desc: '先均衡测速，再用 ffprobe 识别分辨率。从最新切片开始顺序采样 3 个切片，每段最多 6 秒。兼顾检测时长、测速准确度与分辨率识别。',
    values: presetValues({
      'quality.probe_mode': 'full',
      'quality.timeout_secs': 28,
      'quality.speed_timeout_secs': 11,
      'quality.concurrency': 3,
      'quality.sample_bytes_kb': 16384,
      'quality.sample_secs': 6,
      'quality.sample_segments': 3,
      'quality.ffprobe': true,
      'quality.probe_concurrency': 1,
      'quality.max_ffprobe_per_run': 0,
    }),
  },
  {
    id: 'full-accurate-speed',
    label: '完整画质精准测速',
    desc: '先精准测速，再用 ffprobe 识别分辨率。从最新切片开始顺序采样 3 个切片，每段最多 8 秒。适合需要准确速率与分辨率的场景。',
    values: presetValues({
      'quality.probe_mode': 'full',
      'quality.timeout_secs': 34,
      'quality.speed_timeout_secs': 13,
      'quality.concurrency': 3,
      'quality.sample_bytes_kb': 16384,
      'quality.sample_secs': 8,
      'quality.sample_segments': 3,
      'quality.ffprobe': true,
      'quality.probe_concurrency': 1,
      'quality.max_ffprobe_per_run': 0,
    }),
  },
  {
    id: 'large-source',
    label: '大源分批巡检',
    desc: '限制单轮流量、时限与频道数。适合几百个频道的大源。',
    values: presetValues({
      'quality.probe_mode': 'speed',
      'quality.timeout_secs': 10,
      'quality.speed_timeout_secs': 10,
      'quality.concurrency': 6,
      'quality.sample_bytes_kb': 1024,
      'quality.sample_secs': 5,
      'quality.sample_segments': 1,
      'quality.budget_mb_per_run': 512,
      'quality.gate_time_budget_secs': 1800,
      'quality.max_channels_per_run': 200,
    }),
  },
];

/** 预设推荐值的短标签。 */
function presetSummary(values: Record<string, string | number | boolean>): string[] {
  const number = (key: string) => Number(values[key] ?? 0);
  const mode = PROBE_LABEL[String(values['quality.probe_mode'])] ?? '未设置';
  const budget = number('quality.budget_mb_per_run');
  const timeLimit = number('quality.gate_time_budget_secs');
  const channelLimit = number('quality.max_channels_per_run');
  return [
    `档位 ${mode}`,
    `单频道最长 ${number('quality.timeout_secs')} 秒`,
    `全局并发 ${number('quality.concurrency')}`,
    `采样 ${number('quality.sample_bytes_kb')} KiB / ${number('quality.sample_secs')} 秒 / ${number('quality.sample_segments')} 段`,
    budget > 0 ? `流量预算 ${budget} MB` : '流量不限',
    timeLimit > 0 ? `单轮时限 ${timeLimit} 秒` : '时限不限',
    channelLimit > 0 ? `频道上限 ${channelLimit}` : '频道不限',
    values['quality.ffprobe'] ? 'ffprobe 开' : 'ffprobe 关',
  ];
}

/** 检测缓存的草稿状态说明。 */
function cacheSummaryText(
  qualityEnabled: boolean,
  queueEnabled: boolean,
  cacheEnabled: boolean,
  cacheTtl: number,
  cacheMaxEntries: number,
): string {
  if (!qualityEnabled) return '质量校验已关闭，检测缓存不生效。';
  if (!queueEnabled) return '队列准入已关闭（回退旧引擎），检测缓存不生效。';
  if (!cacheEnabled) {
    return '检测缓存已关闭：不复用进程内缓存。成功缓存与最大条目不可用，已填值保留。';
  }
  if (cacheTtl <= 0) {
    return '成功缓存为 0：检测缓存不保存结果，最大条目不可用。已填值保留。';
  }
  return `当前生效：成功结果复用 ${cacheTtl} 秒，最多 ${cacheMaxEntries} 条。`;
}

function resultActionText(item: QualityResult): string {
  if (item.reason === 'guard') {
    return item.action === 'rejected' ? '暂停准入' : '暂停移出';
  }
  return ACTION_LABEL[item.action] ?? item.action;
}

function resultActionTone(item: QualityResult): string {
  if (item.reason === 'guard') return 'warn';
  switch (item.action) {
    case 'admitted':
      return 'ok';
    case 'removed':
    case 'rejected':
      return 'danger';
    case 'hidden':
      return 'warn';
    case 'held':
    case 'removal_paused':
      return 'warn';
    default:
      return 'muted';
  }
}

/** 选择重新校验的目标范围。同步结果用源频道范围，手工结果用频道范围。 */
function rerunTarget(
  item: QualityResult,
):
  | { scope: 'source_channel'; source: string; key: string }
  | { scope: 'channel'; id: string }
  | null {
  if (item.scope === 'sync' && item.source_id && item.source_key) {
    return { scope: 'source_channel', source: item.source_id, key: item.source_key };
  }
  if (item.gid && item.cid) {
    return { scope: 'channel', id: `${item.gid}/${item.cid}` };
  }
  return null;
}

/** 截断原因的中文说明。 */
function truncateReasonText(reason: string): string {
  switch (reason) {
    case 'budget':
      return '流量预算接近上限';
    case 'time':
      return '单轮时限用尽';
    case 'cancelled':
      return '任务取消';
    case 'limit':
      return '单轮频道上限';
    default:
      return '资源限制';
  }
}

/** 运行状态徽章。先看是否进行中，再看终态。 */
function runBadge(status: QualityStatus): { tone: string; text: string } {
  const run = status.run;
  if (!run) return { tone: 'muted', text: '未运行' };
  if (run.state === 'queued') return { tone: 'muted', text: '排队中' };
  if (status.running) return { tone: 'info', text: '进行中' };
  if (run.phase === 'failed' || run.error) return { tone: 'danger', text: '失败' };
  if (run.paused_by_guard) return { tone: 'warn', text: '安全阀暂停' };
  if (run.phase === 'cancelled') return { tone: 'muted', text: '已取消' };
  if (run.truncated) return { tone: 'warn', text: '本轮未覆盖' };
  if (run.measure_only) return { tone: 'info', text: '仅测量' };
  return { tone: 'ok', text: '已完成' };
}

type RunChildStats = {
  total: number;
  queued: number;
  running: number;
  finished: number;
  percent: number | null;
};

/** 统计当前父运行的子任务状态。旧回滚路径没有子任务列表时返回全零。 */
function runChildStats(run: QualityRun): RunChildStats {
  const children = run.children ?? [];
  const total = children.length;
  let queued = 0;
  let running = 0;
  let finished = 0;
  for (const child of children) {
    if (child.state === 'pending') queued += 1;
    else if (child.state === 'running') running += 1;
    else if (
      child.state === 'done' ||
      child.state === 'cancelled' ||
      child.state === 'failed'
    ) {
      finished += 1;
    }
  }
  return {
    total,
    queued,
    running,
    finished,
    percent: total > 0 ? Math.round((finished / total) * 100) : null,
  };
}

/** 校验进度百分比。优先用队列子任务进度，缺省用已测 / 目标。 */
function runPercent(run: QualityRun): number | null {
  if (run.total > 0) {
    return Math.max(0, Math.min(100, Math.round((run.tested / run.total) * 100)));
  }
  return runChildStats(run).percent;
}

function scheduleText(status: QualityStatus): string {
  return qualityScheduleText(status.schedule);
}

function sourcePhaseText(phase: string): string {
  return SOURCE_PHASE_LABEL[phase] ?? (phase || '—');
}

const REASON_LABEL: Record<string, string> = {
  pass: '合格',
  unreachable: '不可达',
  speed_low: '速率低',
  resolution_low: '分辨率低',
  resolution_high: '分辨率高',
  delay_high: '延迟高',
  probe_error: '探测错误',
  source_removed: '源已移除',
  source_disabled: '源已停用',
  source_changed: '源已变更',
  budget: '预算跳过',
  cancelled: '已取消',
  guard: '安全阀暂停',
  unknown: '未校验',
};

const PROBE_LABEL: Record<string, string> = {
  reachability: '连通',
  playlist: '清单',
  speed: '测速',
  full: '完整',
};

const TRIGGER_LABEL: Record<string, string> = {
  manual: '手动',
  schedule: '定时',
};

const RUN_PHASE_LABEL: Record<string, string> = {
  queued: '排队中',
  probing: '校验中',
  done: '已完成',
  truncated: '本轮未覆盖',
  failed: '失败',
  cancelled: '已取消',
  paused_by_guard: '安全阀暂停',
};

const SOURCE_PHASE_LABEL: Record<string, string> = {
  fetching: '抓取清单',
  parsing: '解析清单',
  gating: '质量门控',
  applying: '应用变更',
  done: '已完成',
  paused: '已暂停',
  cancelled: '已中止',
};

const OVERRIDE_LABEL: Record<string, string> = {
  enabled: '开关',
  min_speed_mib: '最低速率',
  fallback_speed_mib: '兜底速率',
  max_delay_ms: '最大延迟',
  min_resolution: '最低分辨率',
  max_resolution: '最高分辨率',
  resolution_speed_map: '分辨率速率表',
  host_cache: '同 Host 测速复用',
  stale_keep_secs: '失败宽限',
};

function timeText(epoch: number): string {
  if (!Number.isFinite(epoch) || epoch <= 0) return '—';
  return new Date(epoch * 1000).toLocaleString('zh-CN', { hour12: false });
}

/** 状态条用的短时间。当天只显示时与分。 */
function shortTimeText(epoch: number): string {
  if (!Number.isFinite(epoch) || epoch <= 0) return '—';
  const date = new Date(epoch * 1000);
  const sameDay = date.toDateString() === new Date().toDateString();
  return date.toLocaleString('zh-CN', {
    ...(sameDay ? {} : { month: '2-digit', day: '2-digit' }),
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  });
}

function bytesText(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${bytes} B`;
}

function relativeText(epoch: number): string {
  if (!Number.isFinite(epoch) || epoch <= 0) return '—';
  const diff = Math.max(0, Math.floor(Date.now() / 1000) - epoch);
  if (diff < 60) return '刚刚';
  if (diff < 3600) return `${Math.floor(diff / 60)} 分钟前`;
  if (diff < 86_400) return `${Math.floor(diff / 3600)} 小时前`;
  return `${Math.floor(diff / 86_400)} 天前`;
}

function resolutionText(value: string): string {
  const height = value.split('x')[1];
  return height ? `${height}p` : '—';
}

type QualityRoute = {
  tab: Tab;
  gid: string;
  cid: string;
  source_id: string;
  action: string;
  reason: string;
  q: string;
};

/** 读取 `#/quality/<tab>?...`。 */
function qualityRoute(hash = window.location.hash): QualityRoute {
  const raw = hash.replace(/^#\/?/, '');
  const [path, query = ''] = raw.split('?');
  const parts = path.split('/');
  const tab = TABS.some(([id]) => id === parts[1]) ? (parts[1] as Tab) : 'overview';
  const params = new URLSearchParams(query);
  return {
    tab,
    gid: params.get('gid') ?? '',
    cid: params.get('cid') ?? '',
    source_id: params.get('source_id') ?? '',
    action: params.get('action') ?? '',
    reason: params.get('reason') ?? '',
    q: params.get('q') ?? '',
  };
}

function emptyRoute(tab: Tab): QualityRoute {
  return {
    tab,
    gid: '',
    cid: '',
    source_id: '',
    action: '',
    reason: '',
    q: '',
  };
}

/** 生成地址栏哈希。只写入非空筛选，地址保持短。 */
function routeHash(route: QualityRoute): string {
  const params = new URLSearchParams();
  if (route.source_id) params.set('source_id', route.source_id);
  if (route.gid) params.set('gid', route.gid);
  if (route.cid) params.set('cid', route.cid);
  if (route.action) params.set('action', route.action);
  if (route.reason) params.set('reason', route.reason);
  if (route.q.trim()) params.set('q', route.q.trim());
  const query = params.toString();
  return `#/quality/${route.tab}${query ? `?${query}` : ''}`;
}

function broadcastQualityChanged() {
  window.dispatchEvent(new Event('tv-buddy:quality-changed'));
}

function getPath(root: Cfg, path: string): unknown {
  return path.split('.').reduce<unknown>((acc, key) => {
    if (acc && typeof acc === 'object') return (acc as Cfg)[key];
    return undefined;
  }, root);
}

function setPath(root: Cfg, path: string, value: unknown): Cfg {
  const [head, ...rest] = path.split('.');
  if (rest.length === 0) return { ...root, [head]: value };
  const child = (root[head] ?? {}) as Cfg;
  return { ...root, [head]: setPath(child, rest.join('.'), value) };
}

function asNumber(root: Cfg, path: string): number {
  const value = getPath(root, path);
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  const parsed = Number(value);
  return Number.isFinite(parsed) ? parsed : 0;
}

function asText(root: Cfg, path: string): string {
  const value = getPath(root, path);
  return value === null || value === undefined ? '' : String(value);
}

function asBool(root: Cfg, path: string): boolean {
  return getPath(root, path) === true;
}

function asStringList(root: Cfg, path: string): string[] {
  const value = getPath(root, path);
  if (!Array.isArray(value)) return [];
  return value.filter((item): item is string => typeof item === 'string');
}

function cleanDailyTimes(times: string[]): string[] {
  return [...new Set(times.map((value) => value.trim()).filter(Boolean))].sort();
}

type SpeedRow = { resolution: string; speed: string; custom: boolean };

function readSpeedRows(root: Cfg): SpeedRow[] {
  const value = getPath(root, 'quality.rules.resolution_speed_map');
  if (!value || typeof value !== 'object' || Array.isArray(value)) return [];
  return Object.entries(value as Cfg).map(([resolution, speed]) => ({
    resolution,
    speed: speed === null || speed === undefined ? '' : String(speed),
    custom: !PRESET_RESOLUTION_VALUES.has(resolution),
  }));
}

function speedRowsToMap(rows: SpeedRow[]): Record<string, number> {
  const map: Record<string, number> = {};
  for (const row of rows) {
    const resolution = row.resolution.trim();
    const speed = Number(row.speed);
    if (resolution !== '' && Number.isFinite(speed) && speed >= 0) {
      map[resolution] = speed;
    }
  }
  return map;
}

/** 覆盖值 → 可读文本。输出值，不只输出字段名。 */
function overrideValueText(key: string, value: unknown): string {
  switch (key) {
    case 'min_speed_mib':
      return `最低速率 ${String(value)} MiB/s`;
    case 'fallback_speed_mib':
      return `兜底速率 ${String(value)} MiB/s`;
    case 'max_delay_ms':
      return `最大延迟 ${String(value)} ms`;
    case 'min_resolution':
      return `最低分辨率 ${String(value)}`;
    case 'max_resolution':
      return `最高分辨率 ${String(value)}`;
    case 'resolution_speed_map': {
      const map =
        value && typeof value === 'object' ? Object.entries(value as Record<string, number>) : [];
      return `分辨率速率表 ${map.map(([label, speed]) => `${label}=${speed}`).join(' ')}`;
    }
    case 'host_cache':
      return `同 Host 测速复用 ${value === false ? '关' : '开'}`;
    case 'stale_keep_secs':
      return `失败宽限 ${String(value)} 秒`;
    default:
      return `${OVERRIDE_LABEL[key] ?? key} ${String(value)}`;
  }
}

/** 质量三态值 → 列文本。 */
function qualityModeText(value: unknown): string {
  if (value === true) return '必检';
  if (value === false) return '免检';
  return '继承';
}

/** 源频道键的显示文本。地址键只显示摘要。 */
function sourceChannelLabel(key: string): string {
  return key.startsWith('url:') ? `地址 ${key.slice(4, 12)}` : key;
}

/** 源内手动检测范围的目标数据。 */
type SourceScopeTarget = {
  groups: string[];
  /** 仅含物化频道的 `source_key`，可直接作为 `source_channel` 范围键。 */
  channels: Array<{ key: string; label: string }>;
  /** 源频道规则键 → 可匹配的物化频道 `source_key`。 */
  keyMap: Record<string, string>;
};

type DetectScope = 'source' | 'source_group' | 'source_channel';

type DetectRequest = {
  sourceId?: string;
  scope?: DetectScope;
  group?: string;
  key?: string;
};

const EMPTY_SCOPE_TARGET: SourceScopeTarget = {
  groups: [],
  channels: [],
  keyMap: {},
};

function readMapKeys(value: unknown): string[] {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return [];
  return Object.keys(value as Cfg);
}

/** 去掉规则键末尾的 `#<8 位十六进制>` 后缀。 */
function keyBase(key: string): string {
  return key.replace(/#[0-9a-fA-F]{8}$/, '');
}

/** 物化频道可匹配的源频道规则键，与后端 `naming::channel_quality_keys` 对齐。 */
function channelQualityKeys(channel: Cfg): string[] {
  const url = String(channel.url ?? '').trim();
  if (!url) return [];
  const urlHash = sha256Hex(url);
  const address = url.split('$')[0]?.trim() ?? '';
  const addressKey = `url:${sha256Hex(address)}`;
  const tvgId = String(channel.tvg_id ?? '').trim().toLowerCase();
  const sourceName = String(channel.source_name ?? '').trim();
  const name = sourceName !== '' ? sourceName : String(channel.name ?? '').trim();
  const groupTitle = String(channel.group_title ?? '').trim();
  const group = groupTitle === '' ? '(无分组)' : groupTitle;
  const base =
    tvgId !== ''
      ? `id:${tvgId}`
      : name !== ''
        ? `name:${group.toLowerCase()}\u001f${name.toLowerCase()}`
        : `url:${urlHash}`;
  const primary = base.startsWith('url:') ? base : `${base}#${urlHash.slice(0, 8)}`;
  const sourceKey = String(channel.source_key ?? '').trim();
  const fallbackBase =
    sourceKey === '' || sourceKey.startsWith('url:') ? base : keyBase(sourceKey);
  const fallback = fallbackBase.startsWith('url:')
    ? fallbackBase
    : `${fallbackBase}#${urlHash.slice(0, 8)}`;
  return [...new Set([addressKey, `url:${urlHash}`, primary, fallback, sourceKey])].filter(
    (key) => key !== '',
  );
}

/** 从配置汇总每个源可手动检测的上游分组名与物化源频道键。 */
function sourceScopeTargets(
  config: Cfg | null,
  sourceList?: PlaylistSourceConfig[],
): Map<string, SourceScopeTarget> {
  const collected = new Map<
    string,
    {
      groups: Set<string>;
      channels: Map<string, string>;
      keyMap: Map<string, string>;
    }
  >();
  const ensure = (sourceId: string) => {
    let entry = collected.get(sourceId);
    if (!entry) {
      entry = { groups: new Set(), channels: new Map(), keyMap: new Map() };
      collected.set(sourceId, entry);
    }
    return entry;
  };
  const playlist = (config?.playlist ?? {}) as Cfg;
  const rawSources: unknown[] =
    sourceList ?? (Array.isArray(playlist.sources) ? playlist.sources : []);
  for (const raw of rawSources) {
    if (!raw || typeof raw !== 'object') continue;
    const source = raw as Cfg;
    const sourceId = String(source.id ?? '').trim();
    if (!sourceId) continue;
    const entry = ensure(sourceId);
    for (const field of ['group_map', 'quality_groups', 'merge_into', 'merge_new']) {
      for (const rawName of readMapKeys(source[field])) {
        const name = rawName.trim();
        if (name) entry.groups.add(name);
      }
    }
  }
  const groups = config && Array.isArray(config.groups) ? (config.groups as Cfg[]) : [];
  for (const group of groups) {
    if (String(group.access ?? '') === 'archived') continue;
    const channels = Array.isArray(group.channels) ? (group.channels as Cfg[]) : [];
    for (const channel of channels) {
      const sourceId = String(channel.source_id ?? '').trim();
      if (!sourceId) continue;
      const entry = ensure(sourceId);
      const groupTitle = String(channel.group_title ?? '').trim();
      if (groupTitle) entry.groups.add(groupTitle);
      const key = String(channel.source_key ?? '').trim();
      if (!key) continue;
      const name = String(channel.name || channel.id || '').trim();
      entry.channels.set(key, name || sourceChannelLabel(key));
      for (const ruleKey of channelQualityKeys(channel)) {
        const existing = entry.keyMap.get(ruleKey);
        if (existing === undefined) entry.keyMap.set(ruleKey, key);
        else if (existing !== key) entry.keyMap.set(ruleKey, '');
      }
    }
  }
  const result = new Map<string, SourceScopeTarget>();
  for (const [sourceId, entry] of collected) {
    result.set(sourceId, {
      groups: [...entry.groups].sort((left, right) => left.localeCompare(right)),
      channels: [...entry.channels.entries()]
        .map(([key, label]) => ({ key, label }))
        .sort(
          (left, right) =>
            left.label.localeCompare(right.label) || left.key.localeCompare(right.key),
        ),
      keyMap: Object.fromEntries(entry.keyMap),
    });
  }
  return result;
}

/** 配置里的同步源列表，用于手动检测对话框选择源。 */
function configSourceOptions(config: Cfg | null): Array<{ id: string; name: string }> {
  const playlist = (config?.playlist ?? {}) as Cfg;
  const sources = Array.isArray(playlist.sources) ? (playlist.sources as Cfg[]) : [];
  return sources
    .filter((source) => String(source.mode ?? '') === 'sync')
    .map((source) => ({
      id: String(source.id ?? '').trim(),
      name: String(source.name || source.id || '未命名').trim(),
    }))
    .filter((source) => source.id !== '');
}

/** 手动检测范围对话框：选择源、上游分组或源频道，并可忽略缓存。 */
function ManualDetectModal({
  sources,
  scopeTargets,
  initialSourceId = '',
  initialScope = 'source',
  initialGroup = '',
  initialKey = '',
  onResult,
  onQueued,
  onClose,
}: {
  sources: Array<{ id: string; name: string }>;
  scopeTargets: Map<string, SourceScopeTarget>;
  initialSourceId?: string;
  initialScope?: DetectScope;
  initialGroup?: string;
  initialKey?: string;
  onResult: (success: boolean, message: string) => void;
  onQueued?: () => void;
  onClose: () => void;
}) {
  const startSourceId = initialSourceId || sources[0]?.id || '';
  const [sourceId, setSourceId] = useState(startSourceId);
  const [scope, setScope] = useState<DetectScope>(initialScope);
  const [group, setGroup] = useState(() => {
    const initial = initialGroup.trim();
    if (initial) return initial;
    return scopeTargets.get(startSourceId)?.groups[0] ?? '';
  });
  const [key, setKey] = useState(() => {
    const initial = initialKey.trim();
    if (initial) return initial;
    return scopeTargets.get(startSourceId)?.channels[0]?.key ?? '';
  });
  const [bypassCache, setBypassCache] = useState(true);
  const [busy, setBusy] = useState(false);
  const targets = scopeTargets.get(sourceId) ?? EMPTY_SCOPE_TARGET;
  const groupOptions = useMemo(() => {
    const names = [...targets.groups];
    const initial = sourceId === initialSourceId ? initialGroup.trim() : '';
    if (initial && !names.includes(initial)) names.unshift(initial);
    return names;
  }, [initialGroup, initialSourceId, sourceId, targets.groups]);
  const channelOptions = targets.channels;

  const changeSource = (next: string) => {
    setSourceId(next);
    const nextTargets = scopeTargets.get(next) ?? EMPTY_SCOPE_TARGET;
    setGroup(nextTargets.groups[0] ?? '');
    setKey(nextTargets.channels[0]?.key ?? '');
  };

  const canSubmit =
    sourceId.trim() !== '' &&
    (scope === 'source' ||
      (scope === 'source_group' && group.trim() !== '') ||
      (scope === 'source_channel' && key.trim() !== ''));

  const submit = async () => {
    if (!canSubmit || busy) return;
    setBusy(true);
    try {
      const request: QualityRunRequest =
        scope === 'source'
          ? { scope: 'source', id: sourceId, bypassCache }
          : scope === 'source_group'
            ? {
                scope: 'source_group',
                source: sourceId,
                group: group.trim(),
                bypassCache,
              }
            : {
                scope: 'source_channel',
                source: sourceId,
                key: key.trim(),
                bypassCache,
              };
      const result = await runQuality(request);
      onResult(true, manualRunMessage(result));
      broadcastQualityChanged();
      onQueued?.();
      onClose();
    } catch (error) {
      onResult(false, error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      title="手动检测"
      onClose={onClose}
      footer={
        <>
          <button type="button" className="ghost" onClick={onClose} disabled={busy}>
            取消
          </button>
          <button
            type="button"
            onClick={() => void submit()}
            disabled={busy || !canSubmit}
          >
            {busy ? '正在排入…' : '开始检测'}
          </button>
        </>
      }
    >
      <p className="hint">
        按已保存的配置与质量规则检测；不保存规则草稿。质量关闭时只测量。
      </p>
      {sources.length === 0 ? (
        <p className="hint">没有可检测的同步源。请先添加并同步源。</p>
      ) : null}
      <div className="fields">
        <Field
          label="订阅源"
          tip="选择要手动检测的同步源。范围可以继续缩小到源内上游分组或源频道。"
        >
          <Select
            ariaLabel="订阅源"
            value={sourceId}
            placeholder="选择订阅源"
            searchable
            searchPlaceholder="搜索来源"
            options={sources.map((source) => ({
              value: source.id,
              label: source.name || source.id,
            }))}
            onChange={changeSource}
            disabled={busy || sources.length === 0}
          />
        </Field>
        <Field label="检测范围" tip="整个源覆盖该源全部物化频道与待处理候选。">
          <Select
            ariaLabel="检测范围"
            value={scope}
            compact
            options={[
              {
                value: 'source',
                label: '整个源',
                desc: '检测该源全部频道与待处理候选。',
              },
              {
                value: 'source_group',
                label: '上游分组',
                desc: '只检测源内一个上游分组。',
              },
              {
                value: 'source_channel',
                label: '源频道',
                desc: '只检测源内一个频道键。',
              },
            ]}
            onChange={(next) => setScope(next as DetectScope)}
            disabled={busy || sources.length === 0}
          />
        </Field>
        {scope === 'source_group' ? (
          <Field
            label="上游分组"
            hint={
              groupOptions.length === 0
                ? '该源没有已知的上游分组；请先同步源，或到规则页设置分组覆盖。'
                : undefined
            }
          >
            <Select
              ariaLabel="上游分组"
              value={group}
              placeholder="选择上游分组"
              options={groupOptions.map((name) => ({ value: name, label: name }))}
              onChange={setGroup}
              disabled={busy || groupOptions.length === 0}
              searchable
              searchPlaceholder="搜索上游分组"
            />
          </Field>
        ) : null}
        {scope === 'source_channel' ? (
          <Field
            label="源频道"
            hint={
              channelOptions.length === 0
                ? '该源没有已知的源频道键；请先同步源。'
                : undefined
            }
          >
            <Select
              ariaLabel="源频道"
              value={key}
              placeholder="选择源频道"
              options={channelOptions.map((item) => ({
                value: item.key,
                label: item.label,
                desc: sourceChannelLabel(item.key),
              }))}
              onChange={setKey}
              disabled={busy || channelOptions.length === 0}
              searchable
              searchPlaceholder="搜索源频道"
            />
          </Field>
        ) : null}
        <Field
          label="缓存"
          tip="默认忽略缓存，做一次真实探测。取消勾选后可复用短时间内通过的测量。"
        >
          <BypassCacheOption checked={bypassCache} onChange={setBypassCache} />
        </Field>
      </div>
    </Modal>
  );
}

/** 覆盖对象 → 质量检测列与阈值摘要列。 */
function overrideSummary(value: unknown): { mode: string; thresholds: string } {
  if (!value || typeof value !== 'object') {
    return { mode: '继承', thresholds: '继承' };
  }
  const entries = Object.entries(value as Cfg).filter(
    ([, item]) => item !== null && item !== undefined,
  );
  const enabled = entries.find(([key]) => key === 'enabled')?.[1];
  const thresholds = entries
    .filter(([key]) => key !== 'enabled')
    .map(([key, item]) => overrideValueText(key, item))
    .join('、');
  return {
    mode: qualityModeText(enabled),
    thresholds: thresholds || '继承',
  };
}

type OverrideRow = {
  key: string;
  scope: string;
  target: string;
  mode: string;
  thresholds: string;
  layer: string;
  /** 源、上游分组与源频道行可手动检测；其余行为空。 */
  detect?: DetectRequest;
  /** 源频道规则键无法定位物化频道时的禁用原因。 */
  detectHint?: string;
};

/** 顶部状态条：所有标签共用，显示开关、调度、进度与告警。 */
function QualityStatusBar({
  status,
  busy,
  onOpenOverview,
  onCancel,
}: {
  status: QualityStatus | null;
  busy: boolean;
  onOpenOverview: () => void;
  onCancel: () => void;
}) {
  if (!status) return null;
  const run = status.run;
  const childStats = run ? runChildStats(run) : null;
  const percent = run ? runPercent(run) : null;
  const queueing = run?.state === 'queued';
  const useChildren = Boolean(run && run.total <= 0 && childStats && childStats.total > 0);
  const warnings =
    status.source_errors.length +
    (status.guard.tripped ? 1 : 0) +
    (status.counts.probe_errors_7d > 0 ? 1 : 0);
  return (
    <section className="quality-status" aria-label="质量校验状态">
      <div className="quality-status-main">
        <Badge tone={status.enabled ? 'ok' : 'muted'}>
          {status.enabled ? '已开启' : '已关闭'}
        </Badge>
        <span className="quality-status-text">{scheduleText(status)}</span>
        <span className="quality-status-dot" aria-hidden="true">
          ·
        </span>
        <span className="quality-status-text">
          下次运行 {shortTimeText(status.schedule.next_run_at)}
        </span>
        {!status.enabled ? (
          <span className="quality-status-text">手动运行只测量</span>
        ) : null}
      </div>
      <div className="quality-status-run">
        {status.running && run ? (
          <>
            <div className="quality-run-progress-head">
              <span>{queueing ? '排队中' : '正在校验'}</span>
              <span className="mono">
                {queueing
                  ? `第 ${Math.max(1, run.queue_position)} 位 · 等待 ${run.queued_secs} 秒`
                  : useChildren && childStats
                    ? `子任务 ${childStats.finished} / ${childStats.total}`
                    : `${run.tested} / 目标 ${run.total}`}
              </span>
            </div>
            <div
              className={`quality-run-bar${percent === null ? ' empty' : ''}`}
              role="progressbar"
              aria-label={queueing ? '排队状态' : '校验进度'}
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={percent ?? undefined}
              aria-valuetext={
                queueing
                  ? `队列第 ${Math.max(1, run.queue_position)} 位，已等待 ${run.queued_secs} 秒`
                  : useChildren && childStats
                    ? `子任务已完成 ${childStats.finished} / ${childStats.total}`
                    : `已测 ${run.tested} / 目标 ${run.total}`
              }
            >
              <span style={{ width: `${percent ?? 0}%` }} />
            </div>
          </>
        ) : run ? (
          <span className="quality-status-text">
            上次运行 {relativeText(run.started_at)} · 准入 {run.admitted} / 移出{' '}
            {run.removed}
            {run.truncated ? ` · 未覆盖 ${run.remaining}` : ''}
          </span>
        ) : (
          <span className="quality-status-text">还没有运行记录</span>
        )}
      </div>
      {warnings > 0 ? (
        <button
          type="button"
          className="quality-status-alert"
          title="查看概览中的警告"
          onClick={onOpenOverview}
        >
          <Badge tone={status.guard.tripped ? 'danger' : 'warn'}>
            {warnings} 项需要处理
          </Badge>
        </button>
      ) : null}
      {status.running ? (
        <button className="ghost" onClick={onCancel} disabled={busy}>
          取消任务
        </button>
      ) : null}
    </section>
  );
}

/** 校验进度：子任务进度或已测数量。 */
function RunProgress({ run }: { run: QualityRun }) {
  const stats = runChildStats(run);
  const percent = runPercent(run);
  const useChildren = run.total <= 0 && stats.total > 0;
  const label = useChildren
    ? `子任务 ${stats.finished} / ${stats.total}`
    : `已测 ${run.tested} / 目标 ${run.total}`;
  const aria = useChildren
    ? `子任务已完成 ${stats.finished} / ${stats.total}`
    : `已测 ${run.tested} / ${run.total}`;
  return (
    <div className="quality-run-progress">
      <div className="quality-run-progress-head">
        <span>{label}</span>
        <strong>{percent === null ? '准备中' : `${percent}%`}</strong>
      </div>
      <div
        className={`quality-run-bar${percent === null ? ' empty' : ''}`}
        role="progressbar"
        aria-label={useChildren ? '子任务进度' : '校验进度'}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={percent ?? undefined}
        aria-valuetext={aria}
      >
        <span style={{ width: `${percent ?? 0}%` }} />
      </div>
    </div>
  );
}

/** 概览标签。 */
function OverviewTab({
  status,
  onRun,
  onOpenRules,
  onOpenCache,
  onOpenSources,
  onOpenResults,
}: {
  status: QualityStatus | null;
  onRun: () => void;
  onOpenRules: () => void;
  onOpenCache: () => void;
  onOpenSources: () => void;
  onOpenResults: (params?: Partial<QualityRoute>) => void;
}) {
  if (!status) return <Empty text="正在读取质量状态…" icon="activity" />;
  const run = status.run;
  const badge = runBadge(status);
  const childStats = run ? runChildStats(run) : null;
  const queuedTasks = run
    ? childStats && childStats.total > 0
      ? childStats.queued
      : run.state === 'queued'
        ? 1
        : 0
    : 0;
  const runningTasks = run
    ? childStats && childStats.total > 0
      ? childStats.running
      : status.running && run.state !== 'queued'
        ? 1
        : 0
    : 0;
  const warnings: Array<{
    key: string;
    tone: string;
    badge: string;
    text: string;
    actions: Array<{ label: string; onClick: () => void }>;
  }> = [];
  if (status.guard.tripped) {
    const guardActions = [
      {
        label: '查看结果',
        onClick: () => onOpenResults({ action: 'removal_paused' }),
      },
    ];
    if (status.guard.sync_tripped) {
      guardActions.push({ label: '查看来源', onClick: onOpenSources });
    }
    guardActions.push({ label: '调整规则', onClick: onOpenRules });
    warnings.push({
      key: 'guard',
      tone: 'danger',
      badge: '安全阀',
      text: `上一轮移出达到阈值，成员变更已暂停。阈值：${(
        status.guard.max_remove_ratio * 100
      ).toFixed(0)}%，至少 ${status.guard.min_remove_count} 个。`,
      actions: guardActions,
    });
  }
  for (const source of status.source_errors) {
    warnings.push({
      key: `source-${source.id}`,
      tone: 'warn',
      badge: '源抓取',
      text: `${source.name || source.id}：${source.error}`,
      actions: [{ label: '查看来源', onClick: onOpenSources }],
    });
  }
  if (status.counts.probe_errors_7d > 0) {
    warnings.push({
      key: 'probe',
      tone: 'warn',
      badge: '探测错误',
      text: `近 7 天有 ${status.counts.probe_errors_7d} 条探测错误，请检查解析脚本或探测地址。`,
      actions: [
        {
          label: '查看结果',
          onClick: () => onOpenResults({ reason: 'probe_error' }),
        },
      ],
    });
  }
  return (
    <>
      {warnings.length > 0 ? (
        <Card title="需要处理" note={`${warnings.length} 项，按影响排序`}>
          <ul className="quality-warnings">
            {warnings.map((item) => (
              <li key={item.key}>
                <Badge tone={item.tone}>{item.badge}</Badge>
                <span title={item.text}>{item.text}</span>
                <div className="quality-warning-actions">
                  {item.actions.map((action) => (
                    <button
                      key={action.label}
                      type="button"
                      className="quality-link"
                      onClick={action.onClick}
                    >
                      {action.label}
                    </button>
                  ))}
                </div>
              </li>
            ))}
          </ul>
          {status.guard.tripped ? (
            <p className="quality-guard-hint">
              保存安全阀设置后，本提示立即消失。
              {status.guard.quality_tripped
                ? ' 校验触发的暂停：先查看结果。符合预期时，调整阈值或关闭安全阀并保存。不符合预期时，修复规则或探测。然后做一次全量校验。全量校验不触发安全阀时，本提示消失。'
                : ''}
              {status.guard.sync_tripped
                ? ' 同步触发的暂停：到来源页查看暂停原因。修复或调整阈值后立即同步。同步成功后，本提示消失。'
                : ''}
            </p>
          ) : null}
        </Card>
      ) : null}
      <div className="stats">
        <div className="stat">
          <div className="k">当前准入</div>
          <div className="v">{status.counts.admitted}</div>
          <div className="hint">结果表中状态为准入的频道数</div>
        </div>
        <div className="stat">
          <div className="k">近 7 天移出</div>
          <div className="v">{status.counts.removed_7d}</div>
          <div className="hint">按结果表的移出记录统计</div>
        </div>
        <div className="stat">
          <div className="k">近 7 天探测错误</div>
          <div className={status.counts.probe_errors_7d > 0 ? 'v danger' : 'v'}>
            {status.counts.probe_errors_7d}
          </div>
          <div className="hint">检查解析脚本或探测地址</div>
        </div>
        <div className="stat">
          <div className="k">同步源</div>
          <div className="v">{status.counts.sources}</div>
          <div className="hint">已配置的同步源</div>
        </div>
        {typeof status.counts.exempt === 'number' ? (
          <div className="stat">
            <div className="k">免检频道</div>
            <div className="v">{status.counts.exempt}</div>
            <div className="hint">显式免检频道不参与质量检测</div>
          </div>
        ) : null}
        <div className="stat">
          <div className="k">排队任务</div>
          <div className="v">{queuedTasks}</div>
          <div className="hint">
            {run?.state === 'queued'
              ? `队列第 ${Math.max(1, run.queue_position)} 位，已等待 ${run.queued_secs} 秒`
              : queuedTasks > 0
                ? '等待空闲槽位与全局并发'
                : '当前没有排队任务'}
          </div>
        </div>
        <div className="stat">
          <div className="k">运行中任务</div>
          <div className="v">{runningTasks}</div>
          <div className="hint">
            {runningTasks > 0
              ? '正在执行探测的槽任务'
              : run?.state === 'queued'
                ? '等待调度'
                : '当前没有运行任务'}
          </div>
        </div>
      </div>
      <div className="quality-overview-grid">
        <div className="quality-overview-main">
          <Card
            title="最近任务"
            note={
              run
                ? `${TRIGGER_LABEL[run.trigger] ?? run.trigger} · ${
                    RUN_PHASE_LABEL[run.phase] ?? (run.phase || '—')
                  }`
                : '还没有运行记录'
            }
            actions={<Badge tone={badge.tone}>{badge.text}</Badge>}
          >
            {run ? (
              <>
                <RunProgress run={run} />
                <div className="quality-run-metrics">
                  <div>
                    <span>准入</span>
                    <strong>{run.admitted}</strong>
                  </div>
                  <div>
                    <span>移出</span>
                    <strong>{run.removed}</strong>
                  </div>
                  <div>
                    <span>拒绝</span>
                    <strong>{run.rejected}</strong>
                  </div>
                  <div>
                    <span>跳过</span>
                    <strong>{run.skipped}</strong>
                  </div>
                </div>
                <dl className="quality-run-meta">
                  <dt>开始</dt>
                  <dd>{timeText(run.started_at)}</dd>
                  <dt>流量</dt>
                  <dd>{bytesText(run.bytes)}</dd>
                  <dt>排队</dt>
                  <dd>
                    {run.state === 'queued'
                      ? `第 ${Math.max(1, run.queue_position)} 位 · 等待 ${run.queued_secs} 秒`
                      : run.queued_secs > 0
                        ? `已等待 ${run.queued_secs} 秒`
                        : '—'}
                  </dd>
                  <dt>探测</dt>
                  <dd>
                    真实 {run.real_probes} · 缓存复用 {run.cache_reused} · Host 复用{' '}
                    {run.host_reused}
                  </dd>
                  <dt>任务</dt>
                  <dd className="mono">{run.run_id}</dd>
                </dl>
                {run.measure_only ? (
                  <div className="msg info">
                    质量已关闭，本次只测量，不改变分组与订阅。
                  </div>
                ) : null}
                {run.paused_by_guard ? (
                  <div className="msg warn">
                    本轮移出达到安全阀阈值，成员变更已暂停。
                  </div>
                ) : null}
                {run.truncated && run.phase !== 'cancelled' ? (
                  <div className="msg warn">
                    本轮因{truncateReasonText(run.truncate_reason)}提前结束，还有{' '}
                    {run.remaining} 个频道未校验。未覆盖频道保留上次结果，下一轮优先。
                  </div>
                ) : null}
                {run.phase === 'cancelled' ? (
                  <div className="msg info">
                    任务已取消，已完成的结果保留。
                    {run.remaining > 0
                      ? `还有 ${run.remaining} 个频道未校验。`
                      : ''}
                  </div>
                ) : null}
                {run.error ? <div className="msg err">{run.error}</div> : null}
              </>
            ) : (
              <Empty
                text={
                  status.running ? '正在校验，结果稍后显示' : '还没有运行记录'
                }
                icon="activity"
                action={
                  status.running ? undefined : (
                    <button type="button" onClick={onRun}>
                      立即校验
                    </button>
                  )
                }
              />
            )}
          </Card>
        </div>
        <aside className="quality-overview-rail">
          <Card
            title="安全阀"
            note="移出过多时暂停成员变更"
            actions={
              <Badge
                tone={
                  status.guard.tripped
                    ? 'danger'
                    : status.guard.enabled
                      ? 'ok'
                      : 'muted'
                }
              >
                {status.guard.tripped
                  ? '已触发'
                  : status.guard.enabled
                    ? '已开启'
                    : '已关闭'}
              </Badge>
            }
          >
            <dl>
              <dt>触发条件</dt>
              <dd>
                移出比例超过 {(status.guard.max_remove_ratio * 100).toFixed(0)}%，且至少{' '}
                {status.guard.min_remove_count} 个
              </dd>
            </dl>
            <div className="quality-card-foot">
              <button type="button" className="ghost" onClick={onOpenRules}>
                调整规则
              </button>
            </div>
          </Card>
          <Card title="分辨率探测" note="完整档读取切片开头识别分辨率">
            <dl>
              <dt>ffprobe</dt>
              <dd>
                <Badge tone={status.ffprobe.installed ? 'ok' : 'muted'}>
                  {status.ffprobe.installed ? '已安装' : '未安装'}
                </Badge>
              </dd>
              <dt>识别</dt>
              <dd>
                <Badge tone={status.ffprobe.enabled ? 'ok' : 'muted'}>
                  {status.ffprobe.enabled ? '已启用' : '已关闭'}
                </Badge>
              </dd>
            </dl>
            {status.ffprobe.note ? (
              <div className="hint">{status.ffprobe.note}</div>
            ) : null}
            <div className="quality-card-foot">
              <button type="button" className="ghost" onClick={onOpenRules}>
                查看规则
              </button>
            </div>
          </Card>
          <Card
            title="检测缓存"
            note="只合并短时间内重复的探测；失败判定不复用"
          >
            <dl>
              <dt>条目</dt>
              <dd className="mono">{status.cache.entries}</dd>
              <dt>命中</dt>
              <dd className="mono">{status.cache.hits}</dd>
              <dt>未命中</dt>
              <dd className="mono">{status.cache.misses}</dd>
              <dt>合并</dt>
              <dd className="mono">{status.cache.single_flight_merged}</dd>
              <dt>绕过</dt>
              <dd className="mono">{status.cache.bypassed}</dd>
              <dt>过期 / 驱逐</dt>
              <dd className="mono">
                {status.cache.expired} / {status.cache.evicted}
              </dd>
            </dl>
            <div className="hint">
              缓存只在内存，进程重启后清空。当前代次 {status.cache.epoch}。
            </div>
            <div className="quality-card-foot">
              <button type="button" className="ghost" onClick={onOpenCache}>
                调整缓存
              </button>
            </div>
          </Card>
        </aside>
      </div>
    </>
  );
}

/** 规则标签。 */
function RulesTab({
  status,
  focus,
  onFocusDone,
  onOpenOverview,
  onSaved,
  onQueued,
  onDirtyChange,
}: {
  status: QualityStatus | null;
  focus: RulesFocus | null;
  onFocusDone: () => void;
  onOpenOverview: () => void;
  onSaved: () => void;
  onQueued: () => void;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const { node, ok, err } = useToast();
  const summaryId = useId();
  const limitAdviceId = useId();
  const cacheCardRef = useRef<HTMLDivElement | null>(null);
  const cacheTitleRef = useRef<HTMLHeadingElement | null>(null);
  const [draft, setDraft] = useState<Cfg | null>(null);
  const [original, setOriginal] = useState<Cfg | null>(null);
  /** 首次读取配置；失败时保留重试入口。 */
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState('');
  const [busy, setBusy] = useState('');
  const [preview, setPreview] = useState<number[]>([]);
  const [previewError, setPreviewError] = useState('');
  const [speedRows, setSpeedRows] = useState<SpeedRow[]>([]);
  const [confirmDiscard, setConfirmDiscard] = useState(false);
  const [selectedPreset, setSelectedPreset] = useState('');
  const [detect, setDetect] = useState<DetectRequest | null>(null);

  const load = useCallback(async () => {
    setLoadError('');
    try {
      const config = await api<Cfg>('GET', '/config');
      setDraft(config);
      setOriginal(config);
      setSpeedRows(readSpeedRows(config));
      setSelectedPreset('');
      setConfirmDiscard(false);
      onDirtyChange(false);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setLoadError(message);
      err(message);
    } finally {
      setLoading(false);
    }
  }, [err, onDirtyChange]);

  useEffect(() => {
    void load();
  }, [load]);

  // 离开规则页时清掉脏标记。切页确认由页面容器处理。
  useEffect(() => () => onDirtyChange(false), [onDirtyChange]);

  const cacheReady = !loading && draft !== null;

  // 从概览「调整缓存」进入时，等配置加载完成再定位到缓存卡片。
  useEffect(() => {
    if (focus !== 'cache' || !cacheReady) return;
    const card = cacheCardRef.current;
    if (!card) return;
    const reduce = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    card.scrollIntoView({
      block: 'start',
      behavior: reduce ? 'auto' : 'smooth',
    });
    cacheTitleRef.current?.focus({ preventScroll: true });
    onFocusDone();
  }, [focus, cacheReady, onFocusDone]);

  const update = (path: string, value: unknown) => {
    setSelectedPreset('');
    setDraft((prev) => (prev ? setPath(prev, path, value) : prev));
  };

  const preset = QUALITY_PRESETS.find((item) => item.id === selectedPreset) ?? null;

  const applyPreset = () => {
    if (!preset || busy !== '') return;
    setDraft((prev) => {
      if (!prev) return prev;
      let next = prev;
      for (const [path, value] of Object.entries(preset.values)) {
        next = setPath(next, path, value);
      }
      return next;
    });
    setPreview([]);
    setPreviewError('');
    ok(`已套用「${preset.label}」，保存规则后生效`);
  };

  const commitSpeedRows = (next: SpeedRow[]) => {
    setSpeedRows(next);
    update('quality.rules.resolution_speed_map', speedRowsToMap(next));
  };

  /** 只有质量子树参与比较。分组与频道很多时，整份配置比较太贵。 */
  const dirty = useMemo(
    () =>
      draft !== null &&
      original !== null &&
      JSON.stringify(getPath(draft, 'quality')) !==
        JSON.stringify(getPath(original, 'quality')),
    [draft, original],
  );

  useEffect(() => {
    onDirtyChange(dirty);
  }, [dirty, onDirtyChange]);

  const discard = async () => {
    setConfirmDiscard(false);
    setBusy('discard');
    await load();
    setBusy('');
  };

  const previewSchedule = async () => {
    if (!draft) return;
    const raw = asText(draft, 'quality.schedule');
    const mode = raw === 'cron' || raw === 'daily' ? raw : 'interval';
    const dailyTimes = cleanDailyTimes(asStringList(draft, 'quality.daily_times'));
    setPreviewError('');
    if (mode === 'daily' && dailyTimes.length === 0) {
      setPreview([]);
      setPreviewError('每天定时至少需要一个时间点');
      return;
    }
    setBusy('preview');
    try {
      const result = await previewQualitySchedule({
        mode,
        cron: asText(draft, 'quality.cron'),
        interval_hours: asNumber(draft, 'quality.interval_hours'),
        daily_times: dailyTimes,
      });
      setPreview(result.times ?? []);
    } catch (error) {
      setPreview([]);
      setPreviewError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
    }
  };

  const save = async () => {
    if (!draft) return;
    const rawSchedule = asText(draft, 'quality.schedule');
    const dailyTimes = cleanDailyTimes(asStringList(draft, 'quality.daily_times'));
    if (rawSchedule === 'daily' && dailyTimes.length === 0) {
      err('每天定时至少需要一个时间点');
      return;
    }
    setBusy('save');
    try {
      const payload = setPath(draft, 'quality.daily_times', dailyTimes);
      const revision = await putConfig(payload);
      const saved = { ...payload, revision };
      setDraft(saved);
      setOriginal(saved);
      ok('质量规则已保存');
      onSaved();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
    }
  };

  const scopeTargets = useMemo(() => sourceScopeTargets(original), [original]);
  const sourceOptions = useMemo(() => configSourceOptions(original), [original]);

  const overrideRows = useMemo<OverrideRow[]>(() => {
    if (!draft) return [];
    const rows: OverrideRow[] = [];
    const toggleMap = (value: unknown): [string, unknown][] =>
      value && typeof value === 'object' ? Object.entries(value as Cfg) : [];
    const sources = Array.isArray(getPath(draft, 'playlist.sources'))
      ? (getPath(draft, 'playlist.sources') as Cfg[])
      : [];
    for (const source of sources) {
      const sourceId = String(source.id ?? '');
      const name = String(source.name || source.id || '未命名');
      const summary = overrideSummary(source.quality);
      if (summary.mode !== '继承' || summary.thresholds !== '继承') {
        rows.push({
          key: `source:${sourceId}`,
          scope: '源',
          target: name,
          mode: summary.mode,
          thresholds: summary.thresholds,
          layer: '源',
          detect: { sourceId, scope: 'source' },
        });
      }
      for (const [group, value] of toggleMap(source.quality_groups)) {
        rows.push({
          key: `source-group:${sourceId}:${group}`,
          scope: '源分组',
          target: `${name} / ${group}`,
          mode: qualityModeText(value),
          thresholds: '继承',
          layer: '源分组',
          detect: { sourceId, scope: 'source_group', group },
        });
      }
      for (const [channel, value] of toggleMap(source.quality_channels)) {
        const sourceKey = scopeTargets.get(sourceId)?.keyMap[channel.trim()] ?? '';
        rows.push({
          key: `source-channel:${sourceId}:${channel}`,
          scope: '源频道',
          target: `${name} / ${sourceChannelLabel(channel)}`,
          mode: qualityModeText(value),
          thresholds: '继承',
          layer: '源频道',
          detect: sourceKey
            ? { sourceId, scope: 'source_channel', key: sourceKey }
            : undefined,
          detectHint: sourceKey
            ? undefined
            : '未找到唯一匹配的物化源频道；待处理候选同步后再检测。',
        });
      }
    }
    const groups = Array.isArray(draft.groups) ? (draft.groups as Cfg[]) : [];
    for (const group of groups) {
      const groupName = String(group.name || group.id || '未命名');
      const summary = overrideSummary(group.quality);
      if (summary.mode !== '继承' || summary.thresholds !== '继承') {
        rows.push({
          key: `group:${String(group.id ?? groupName)}`,
          scope: '分组',
          target: groupName,
          mode: summary.mode,
          thresholds: summary.thresholds,
          layer: '分组',
        });
      }
      const channels = Array.isArray(group.channels) ? (group.channels as Cfg[]) : [];
      for (const channel of channels) {
        const channelSummary = overrideSummary(channel.quality);
        if (channelSummary.mode === '继承' && channelSummary.thresholds === '继承') continue;
        rows.push({
          key: `channel:${String(group.id ?? groupName)}:${String(channel.id ?? '')}`,
          scope: '频道',
          target: `${groupName} / ${String(channel.name || channel.id)}`,
          mode: channelSummary.mode,
          thresholds: channelSummary.thresholds,
          layer: '频道',
        });
      }
    }
    return rows;
  }, [draft, scopeTargets]);

  if (loading) return <Loading text="读取质量规则…" />;

  if (!draft) {
    return (
      <>
        <div className="card">
          <Empty
            icon="close"
            text={loadError ? `读取配置失败：${loadError}` : '读取配置失败。'}
            action={
              <button className="ghost" onClick={() => void load()}>
                <Icon name="refresh" size={14} />
                重试
              </button>
            }
          />
        </div>
        {node}
      </>
    );
  }

  const rawSchedule = asText(draft, 'quality.schedule');
  const scheduleMode =
    rawSchedule === 'cron' || rawSchedule === 'daily' ? rawSchedule : 'interval';
  const dailyTimes = asStringList(draft, 'quality.daily_times');
  const configuredProbe = asText(draft, 'quality.probe_mode');
  const ffprobeEnabled = asBool(draft, 'quality.ffprobe');
  const speedRule =
    asNumber(draft, 'quality.rules.min_speed_mib') > 0 ||
    asNumber(draft, 'quality.rules.fallback_speed_mib') > 0 ||
    speedRows.some((row) => Number(row.speed) > 0);
  const resolutionRule =
    asText(draft, 'quality.rules.min_resolution').trim() !== '' ||
    asText(draft, 'quality.rules.max_resolution').trim() !== '';
  // 对齐后端 `required_probe_mode`：完整档不因规则降级，只在 ffprobe 关闭时降为测速。
  const actualProbe =
    configuredProbe === 'full'
      ? ffprobeEnabled
        ? 'full'
        : 'speed'
      : speedRule
        ? 'speed'
        : resolutionRule && configuredProbe === 'reachability'
          ? 'playlist'
          : configuredProbe;
  const cacheEnabled = asBool(draft, 'quality.probe_cache_enabled');
  const cacheTtl = asNumber(draft, 'quality.probe_cache_ttl_secs');
  const cacheMaxEntries = asNumber(draft, 'quality.probe_cache_max_entries');
  const qualityEnabled = asBool(draft, 'quality.enabled');
  const queueEnabled = asBool(draft, 'quality.queue_enabled');
  const timeoutSecs = asNumber(draft, 'quality.timeout_secs');
  const speedTimeoutSecs = asNumber(draft, 'quality.speed_timeout_secs');
  const sampleSecs = asNumber(draft, 'quality.sample_secs');
  const sampleBytesKb = asNumber(draft, 'quality.sample_bytes_kb');
  const sampleSegments = asNumber(draft, 'quality.sample_segments');
  const limitAdvice = qualityLimitAdvice({
    probeMode: actualProbe,
    timeoutSecs,
    speedTimeoutSecs,
    sampleSecs,
    sampleSegments,
    sampleBytesKb,
    ffprobe: ffprobeEnabled,
    ffprobeTimeoutSecs: asNumber(draft, 'quality.ffprobe_timeout_secs'),
  });
  const applyLimitSuggestions = () => {
    if (!limitAdvice.canApply) return;
    setSelectedPreset('');
    const nextValues = appliedLimitValues(
      { timeoutSecs, speedTimeoutSecs },
      limitAdvice,
    );
    setDraft((prev) => {
      if (!prev) return prev;
      let next = prev;
      if (nextValues.timeoutSecs !== timeoutSecs) {
        next = setPath(next, 'quality.timeout_secs', nextValues.timeoutSecs);
      }
      if (nextValues.speedTimeoutSecs !== speedTimeoutSecs) {
        next = setPath(
          next,
          'quality.speed_timeout_secs',
          nextValues.speedTimeoutSecs,
        );
      }
      return next;
    });
  };
  const channelTimeoutHint = limitAdvice.sampling
    ? limitAdvice.suggestedChannelWithinMax
      ? `秒，1–120；建议至少 ${limitAdvice.suggestedChannelTimeoutSecs} 秒`
      : `秒，1–120；按当前采样需 ${limitAdvice.suggestedChannelTimeoutSecs} 秒，超过上限`
    : '秒，1–120';
  const speedTimeoutHint = limitAdvice.sampling
    ? `秒，1–120；建议至少 ${limitAdvice.suggestedSpeedTimeoutSecs} 秒`
    : '秒，1–120';
  const probeHint =
    configuredProbe === 'full' && !ffprobeEnabled
      ? '实际档位：测速（ffprobe 未启用）'
      : actualProbe === configuredProbe
        ? undefined
        : `实际档位：${PROBE_LABEL[actualProbe] ?? actualProbe}（规则自动提升）`;
  return (
    <>
      {node}
      <div className="card">
        <div className="card-head">
          <div className="card-head-text">
            <h2>运行参数</h2>
            <span className="muted">保存后立即生效</span>
          </div>
          <div className="card-actions">
            <button
              className="ghost"
              onClick={() => (dirty ? setConfirmDiscard(true) : void load())}
              disabled={busy !== ''}
            >
              {dirty ? '放弃更改' : '重新读取'}
            </button>
            <button
              onClick={() => void save()}
              disabled={busy !== '' || !dirty}
              title={dirty ? undefined : '没有未保存的更改'}
            >
              {busy === 'save' ? '保存中…' : '保存规则'}
            </button>
          </div>
        </div>
        <div className="fields">
          <Field
            label="场景预设"
            tip="只改运行参数，不改判定阈值与调度。套用后仍需保存规则。"
            hint={preset ? preset.desc : '选择场景后先查看推荐值，再套用到草稿。'}
            className="quality-field-wide"
          >
            <div className="row">
              <Select
                ariaLabel="场景预设"
                value={selectedPreset}
                placeholder="选择场景"
                disabled={busy !== ''}
                options={QUALITY_PRESETS.map((item) => ({
                  value: item.id,
                  label: item.label,
                  desc: item.desc,
                }))}
                onChange={setSelectedPreset}
              />
              <button type="button" onClick={applyPreset} disabled={busy !== '' || !preset}>
                套用到草稿
              </button>
            </div>
            {preset ? (
              <div className="quality-preview">
                <span className="muted">推荐值</span>
                <div className="quality-preview-times">
                  {presetSummary(preset.values).map((text) => (
                    <span className="badge info" key={text}>
                      {text}
                    </span>
                  ))}
                </div>
              </div>
            ) : null}
          </Field>
          <Field label="质量校验" tip="关闭后不再自动准入或移出；手动运行只测量。">
            <Switch
              checked={asBool(draft, 'quality.enabled')}
              onChange={(next) => update('quality.enabled', next)}
              label="质量校验"
            />
          </Field>
          <Field label="调度方式" tip="按固定小时数、cron 表达式或每天固定时间运行。">
            <Select
              ariaLabel="调度方式"
              value={scheduleMode}
              compact
              options={[
                { value: 'interval', label: '按小时', desc: '每 N 小时运行一次。' },
                { value: 'cron', label: 'cron', desc: '按 5 段 cron 表达式运行。' },
                { value: 'daily', label: '每天定时', desc: '每天在固定时间运行，可添加多个时间点。' },
              ]}
              onChange={(next) => {
                update('quality.schedule', next);
                if (next === 'daily') {
                  const times = cleanDailyTimes(asStringList(draft, 'quality.daily_times'));
                  update('quality.daily_times', times.length > 0 ? times : ['03:30']);
                }
                setPreview([]);
                setPreviewError('');
              }}
            />
          </Field>
          {scheduleMode === 'interval' ? (
            <Field
              label="间隔小时"
              tip="每 N 小时运行一轮。周期越长，发现失败越慢，消耗流量越少。"
              hint="1–8760"
            >
              <NumberInput
                min={1}
                max={8760}
                value={asNumber(draft, 'quality.interval_hours')}
                onChange={(value) => update('quality.interval_hours', value)}
              />
            </Field>
          ) : scheduleMode === 'daily' ? (
            <Field
              className="quality-field-wide"
              label="每天时间"
              tip="每天运行的时间，使用服务器时区；可添加多个。"
            >
              <DailyTimesInput
                value={dailyTimes}
                onChange={(next) => update('quality.daily_times', next)}
                ariaLabel="每天时间"
                emptyHint="至少添加一个时间点。"
              />
            </Field>
          ) : (
            <Field
              label="cron 表达式"
              tip="按 5 段 cron 运行，使用服务器时区。适合只在夜间校验。"
              hint="分 时 日 月 周，按服务器时区"
            >
              <input
                value={asText(draft, 'quality.cron')}
                onChange={(event) => update('quality.cron', event.target.value)}
                placeholder="0 */6 * * *"
              />
            </Field>
          )}
          <Field
            label="下次运行预览"
            tip="按当前调度计算未来 3 次运行时间。不会保存配置。"
          >
            <button
              className="ghost"
              onClick={() => void previewSchedule()}
              disabled={busy !== ''}
            >
              {busy === 'preview' ? '计算中…' : '预览未来 3 次'}
            </button>
          </Field>
          <Field
            label="探测档位"
            tip="决定每次探测做多深。档位越高，耗时与流量越多。规则需要更深的数据时，会自动提升档位。完整档是最高一档：先测速，再按需识别分辨率。"
            hint={probeHint}
          >
            <Select
              ariaLabel="探测档位"
              value={asText(draft, 'quality.probe_mode')}
              compact
              options={[
                {
                  value: 'reachability',
                  label: '连通',
                  desc: '只检查能否建立连接。开销最小，适合首次观察或长期巡检。',
                },
                {
                  value: 'playlist',
                  label: '清单',
                  desc: '读取清单并请求首个切片。用于发现坏清单和不可达切片。',
                },
                {
                  value: 'speed',
                  label: '测速',
                  desc: '下载样本并测量速率。需要按速率筛选时选它。',
                },
                {
                  value: 'full',
                  label: '完整',
                  desc: '测速，再用 ffprobe 从切片开头识别分辨率。清单缺少分辨率、又设了分辨率规则时选它。需要启用 ffprobe。',
                },
              ]}
              onChange={(next) => update('quality.probe_mode', next)}
            />
          </Field>
          <Field
            label="单频道检测时长"
            tip="每个频道从开始检测到结束的最长时间。它包含读取清单、测速采样和识别分辨率。达到上限后停止该频道。已测得的数据仍参与判定。"
            hint={channelTimeoutHint}
          >
            <NumberInput
              ariaLabel="单频道检测时长"
              describedBy={limitAdviceId}
              min={1}
              max={120}
              value={timeoutSecs}
              onChange={(value) => update('quality.timeout_secs', value)}
            />
          </Field>
          <Field
            label="单次测速请求超时"
            tip="HLS 变体请求、HLS 切片请求与 ffprobe 等待的最长等待时间。等待时间包含连接、首包等待和采样。实际等待时间不会超过单频道检测时长的剩余时间。连续流采样不使用该值，只受采样时长和单频道检测时长限制。"
            hint={speedTimeoutHint}
          >
            <NumberInput
              ariaLabel="单次测速请求超时"
              describedBy={limitAdviceId}
              min={1}
              max={120}
              value={speedTimeoutSecs}
              onChange={(value) => update('quality.speed_timeout_secs', value)}
            />
          </Field>
          <Field
            label="测速采样时长"
            tip="每个 HLS 切片或每条连续流最多读取的时长。HLS 按采样分段顺序执行。读取上限从收到响应头后开始计时；速率计算包含连接与首包等待。采样时长过短时，首包延迟和瞬时速率波动对结果的影响更大。"
            hint="秒，0.5–30；仅测速档与完整档生效"
          >
            <NumberInput
              ariaLabel="测速采样时长"
              describedBy={limitAdviceId}
              min={0.5}
              max={30}
              step={0.5}
              value={sampleSecs}
              onChange={(value) => update('quality.sample_secs', value)}
            />
          </Field>
          <Field
            label="测速采样字节"
            tip="每个 HLS 切片或每条连续流最多下载的字节数。该值不是总流量上限。HLS 的总采样上限约为该值乘以采样分段数。该值过小时，高速流会被提前截断，首包延迟的影响也会变大。"
            hint="KiB，64–65536"
          >
            <NumberInput
              ariaLabel="测速采样字节"
              describedBy={limitAdviceId}
              min={64}
              max={65536}
              value={sampleBytesKb}
              onChange={(value) => update('quality.sample_bytes_kb', value)}
            />
          </Field>
          <Field
            label="测速采样分段"
            tip="HLS 每次测速采样的切片数。采样从最新切片开始，按从新到旧顺序下载。段数越多，越能平均切片之间的波动。每段都会增加一次首包等待，总耗时也随之增加。连续流不使用该值。"
            hint="1–8；仅测速档与完整档生效"
          >
            <NumberInput
              ariaLabel="测速采样分段"
              describedBy={limitAdviceId}
              min={1}
              max={8}
              value={sampleSegments}
              onChange={(value) => update('quality.sample_segments', value)}
            />
          </Field>
          <div className="field quality-field-wide">
            <div
              className={`msg ${limitAdvice.hasWarning ? 'warn' : 'info'} quality-limit-panel`}
              id={limitAdviceId}
              aria-live="polite"
            >
              {limitAdvice.sampling ? (
                <>
                  <div className="quality-limit-title">参数联动建议</div>
                  <div>
                    {`HLS 请求与 ffprobe 等待建议 ${limitAdvice.suggestedSpeedTimeoutSecs} 秒：采样 ${limitAdvice.sampleSecs} 秒 + 余量 ${QUALITY_SAMPLE_BUFFER_SECS} 秒。连续流采样不使用该值。`}
                  </div>
                  <div>
                    {`单频道检测时长建议 ${limitAdvice.suggestedChannelTimeoutSecs} 秒：HLS 顺序采样 ${limitAdvice.sampleSecs} 秒 × ${limitAdvice.sampleSegments} 段 + 余量 ${QUALITY_SAMPLE_BUFFER_SECS} 秒${limitAdvice.ffprobeReserveSecs > 0 ? ` + ffprobe ${limitAdvice.ffprobeReserveSecs} 秒` : ''}。连续流至少需要 ${limitAdvice.continuousTimeoutSecs} 秒。建议值按整秒向上取整。余量用于连接、首包与清单读取。HLS 每段请求都包含一次首包等待；首包延迟高或清单读取慢时，实际耗时可能超过建议值。`}
                  </div>
                  <div>
                    {`最大采样量：连续流 ${formatSampleSize(limitAdvice.maxContinuousBytesKb)}；HLS ${formatSampleSize(limitAdvice.maxHlsBytesKb)}（${sampleBytesKb} KiB × ${limitAdvice.sampleSegments} 段）。字节上限按每个切片或每条连续流计算。`}
                  </div>
                  {limitAdvice.hasWarning ? (
                    <div className="quality-limit-warnings">
                      {limitAdvice.timeoutShort ? (
                        <div>
                          {`当前单频道检测时长 ${timeoutSecs} 秒，小于建议 ${limitAdvice.suggestedChannelTimeoutSecs} 秒。达到总时长后，后续采样会停止；已读字节仍会计算速率。${
                            limitAdvice.suggestedSampleSecs !== null
                              ? `可把采样时长缩短到 ${limitAdvice.suggestedSampleSecs} 秒以内。`
                              : '请增大单频道检测时长。'
                          }`}
                        </div>
                      ) : null}
                      {limitAdvice.speedTimeoutShort ? (
                        <div>
                          {`当前单次测速请求超时 ${speedTimeoutSecs} 秒，小于建议 ${limitAdvice.suggestedSpeedTimeoutSecs} 秒。HLS 切片请求或 ffprobe 等待可能在完成前超时。`}
                        </div>
                      ) : null}
                      {limitAdvice.speedTimeoutExceedsChannel ? (
                        <div>
                          {`单次测速请求超时 ${speedTimeoutSecs} 秒，大于单频道检测时长 ${timeoutSecs} 秒。实际等待时间不超过剩余时间。`}
                        </div>
                      ) : null}
                      {!limitAdvice.suggestedChannelWithinMax ? (
                        <div>
                          {`建议单频道检测时长 ${limitAdvice.suggestedChannelTimeoutSecs} 秒，超过上限 ${QUALITY_LIMIT_MAX_SECS} 秒。请缩短采样时长或减少采样分段。`}
                        </div>
                      ) : null}
                    </div>
                  ) : (
                    <div>当前参数满足建议值。</div>
                  )}
                  {limitAdvice.canApply ? (
                    <button
                      type="button"
                      className="ghost"
                      onClick={applyLimitSuggestions}
                    >
                      填入建议值
                    </button>
                  ) : null}
                </>
              ) : (
                <>
                  <div className="quality-limit-title">
                    {actualProbe === 'playlist' ? '清单档参数说明' : '连通档参数说明'}
                  </div>
                  <div>
                    {actualProbe === 'playlist'
                      ? '当前为清单档。检测只读取清单与首个切片的响应头。采样时长、采样字节和采样分段不生效。首个切片请求受单次测速请求超时限制。'
                      : '当前为连通档。检测只建立连接，不读取切片。采样时长、采样字节和采样分段不生效。'}
                  </div>
                  {limitAdvice.speedTimeoutExceedsChannel ? (
                    <div>
                      {`单次测速请求超时 ${speedTimeoutSecs} 秒，大于单频道检测时长 ${timeoutSecs} 秒。实际等待时间不超过剩余时间。`}
                    </div>
                  ) : null}
                </>
              )}
            </div>
          </div>
          <Field
            label="校验并发"
            tip="所有检测任务合计的同时探测频道数。调大可缩短一轮耗时，但会占用更多本机带宽；带宽不足时反而测不准。"
            hint="1–32"
          >
            <NumberInput
              min={1}
              max={32}
              value={asNumber(draft, 'quality.concurrency')}
              onChange={(value) => update('quality.concurrency', value)}
            />
          </Field>
          <Field
            label="工作线程"
            tip="同时处理的检测任务数，例如并行处理多个订阅源。它不提高探测并发数；总探测数仍受校验并发限制。"
            hint="1–32"
          >
            <NumberInput
              ariaLabel="工作线程"
              min={1}
              max={32}
              value={asNumber(draft, 'quality.worker_count')}
              onChange={(value) => update('quality.worker_count', value)}
            />
          </Field>
          <Field
            label="单轮流量预算"
            tip="一轮最多下载多少 MB。接近上限时停止本轮，剩余频道留到下一轮。"
            hint="MB，0 = 不限制"
          >
            <NumberInput
              min={0}
              value={asNumber(draft, 'quality.budget_mb_per_run')}
              onChange={(value) => update('quality.budget_mb_per_run', value)}
            />
          </Field>
          <Field
            label="单轮频道上限"
            tip="一轮最多探测多少个频道。超出部分留到下一轮。"
            hint="0 = 不限制"
          >
            <NumberInput
              min={0}
              value={asNumber(draft, 'quality.max_channels_per_run')}
              onChange={(value) => update('quality.max_channels_per_run', value)}
            />
          </Field>
          <Field
            label="单轮时限"
            tip="一轮的墙钟上限。门控、周期和手动校验共用；超时后剩余频道留到下一轮。"
            hint="秒，门控与校验共用；0 = 不限制，最多 86400"
          >
            <NumberInput
              min={0}
              max={86400}
              value={asNumber(draft, 'quality.gate_time_budget_secs')}
              onChange={(value) => update('quality.gate_time_budget_secs', value)}
            />
          </Field>
        </div>
        {previewError ? <div className="msg err">{previewError}</div> : null}
        {preview.length > 0 ? (
          <div className="quality-preview">
            <span className="muted">未来运行</span>
            <div className="quality-preview-times">
              {preview.map((time) => (
                <span className="badge info" key={time}>
                  {timeText(time)}
                </span>
              ))}
            </div>
          </div>
        ) : null}
      </div>
      <div className="card" id="quality-cache-card" ref={cacheCardRef}>
        <div className="card-head">
          <div className="card-head-text">
            <h2 id="quality-cache-title" ref={cacheTitleRef} tabIndex={-1}>
              检测缓存
            </h2>
            <span className="muted">
              按完整 URL 与探测条件缓存完整测量；命中后按当前规则重新判定。只在内存中，保存后立即生效
            </span>
          </div>
          <div className="card-actions">
            <button type="button" className="ghost" onClick={onOpenOverview}>
              查看缓存统计
            </button>
          </div>
        </div>
        <div className="fields">
          <Field
            label="检测缓存"
            tip="合并短时间内重复的探测，不替代定期检测。失败判定不复用。"
          >
            <Switch
              checked={cacheEnabled}
              onChange={(next) => update('quality.probe_cache_enabled', next)}
              label="检测缓存"
            />
          </Field>
          <Field
            label="成功缓存"
            tip="通过判定的测量结果可复用的时长。0 表示不保存结果。"
            hint="秒，0–600；0 = 不复用"
          >
            <NumberInput
              ariaLabel="成功缓存"
              min={0}
              max={600}
              value={cacheTtl}
              disabled={!cacheEnabled}
              describedBy={summaryId}
              onChange={(value) => update('quality.probe_cache_ttl_secs', value)}
            />
          </Field>
          <Field
            label="最大条目"
            tip="进程内缓存条目上限。超出时按最近最少使用淘汰。"
            hint="16–16384"
          >
            <NumberInput
              ariaLabel="最大条目"
              min={16}
              max={16384}
              value={cacheMaxEntries}
              disabled={!cacheEnabled || cacheTtl <= 0}
              describedBy={summaryId}
              onChange={(value) => update('quality.probe_cache_max_entries', value)}
            />
          </Field>
        </div>
        <div className="hint" id={summaryId}>
          {cacheSummaryText(
            qualityEnabled,
            queueEnabled,
            cacheEnabled,
            cacheTtl,
            cacheMaxEntries,
          )}
        </div>
        <div className="hint">
          失败判定不复用；进程重启后清空。手动校验默认忽略缓存。
        </div>
      </div>
      <div className="card quality-rules-card">
        <div className="card-head">
          <div className="card-head-text">
            <h2>判定阈值</h2>
            <span className="muted">频道、分组、来源的覆盖优先于这里的全局值</span>
          </div>
        </div>
        <div className="quality-rules-grid">
          <h3 className="quality-section-title">速率与延迟</h3>
          <Field
            label="最低速率"
            tip="实测速率低于该值时判不合格。需要测速档才能得到速率。"
            hint="MiB/s，0 = 不限制"
          >
            <NumberInput
              min={0}
              step={0.1}
              value={asNumber(draft, 'quality.rules.min_speed_mib')}
              onChange={(value) => update('quality.rules.min_speed_mib', value)}
            />
          </Field>
          <Field
            label="兜底速率"
            tip="分辨率未知或速率表未命中时使用的阈值。设置它会让档位至少升到测速。"
            hint="MiB/s，无法识别分辨率，或速率表未命中时使用；0 = 用最低速率"
          >
            <NumberInput
              min={0}
              step={0.1}
              value={asNumber(draft, 'quality.rules.fallback_speed_mib')}
              onChange={(value) => update('quality.rules.fallback_speed_mib', value)}
            />
          </Field>
          <Field
            label="最大延迟"
            tip="首字节延迟超过该值时判不合格。"
            hint="毫秒，0 = 不限制"
          >
            <NumberInput
              min={0}
              value={asNumber(draft, 'quality.rules.max_delay_ms')}
              onChange={(value) => update('quality.rules.max_delay_ms', value)}
            />
          </Field>
          <h3 className="quality-section-title">分辨率</h3>
          <Field
            label="最低分辨率"
            tip="实际分辨率低于该值时判不合格。需要完整档并启用 ffprobe 才能识别。"
            hint="如 1280x720，留空不限制"
          >
            <input
              value={asText(draft, 'quality.rules.min_resolution')}
              onChange={(event) => update('quality.rules.min_resolution', event.target.value)}
              placeholder="1280x720"
            />
          </Field>
          <Field
            label="最高分辨率"
            tip="实际分辨率高于该值时判不合格。需要完整档并启用 ffprobe 才能识别。"
            hint="如 3840x2160，留空不限制"
          >
            <input
              value={asText(draft, 'quality.rules.max_resolution')}
              onChange={(event) => update('quality.rules.max_resolution', event.target.value)}
              placeholder="3840x2160"
            />
          </Field>
          <Field
            label="分辨率速率要求"
            tip="按实际分辨率取不超过它的最高档。表未命中或分辨率未知时用兜底速率。"
            hint="可选常见分辨率或自定义 WxH；未命中时用兜底速率；空行不保存"
            className="quality-field-wide"
          >
            <table className="quality-speed-table">
              <thead>
                <tr>
                  <th>分辨率</th>
                  <th>最低速率 (MiB/s)</th>
                  <th>操作</th>
                </tr>
              </thead>
              <tbody>
                {speedRows.map((row, index) => {
                  const recommended = recommendedMinSpeed(row.resolution);
                  const recommendId = `quality-speed-recommend-${index}`;
                  return (
                    <tr key={index}>
                    <td data-label="分辨率">
                      <div className="quality-resolution-cell">
                        <Select
                          ariaLabel={`第 ${index + 1} 行分辨率`}
                          value={row.custom ? CUSTOM_RESOLUTION : row.resolution}
                          options={RESOLUTION_OPTIONS}
                          placeholder="选择分辨率"
                          onChange={(next) => {
                            const custom = next === CUSTOM_RESOLUTION;
                            const nextRows = speedRows.map((item, itemIndex) =>
                              itemIndex === index
                                ? {
                                    ...item,
                                    custom,
                                    resolution: custom ? '' : next,
                                  }
                                : item,
                            );
                            commitSpeedRows(nextRows);
                          }}
                        />
                        {row.custom ? (
                          <input
                            aria-label={`第 ${index + 1} 行自定义分辨率`}
                            value={row.resolution}
                            placeholder="如 1600x900"
                            autoFocus={row.resolution === ''}
                            onChange={(event) => {
                              const nextRows = speedRows.map((item, itemIndex) =>
                                itemIndex === index
                                  ? {
                                      ...item,
                                      resolution: event.target.value.replace(/[×X]/g, 'x'),
                                    }
                                  : item,
                              );
                              commitSpeedRows(nextRows);
                            }}
                          />
                        ) : null}
                      </div>
                    </td>
                    <td data-label="最低速率 (MiB/s)">
                      <div className="quality-speed-cell">
                        <input
                          aria-label={`第 ${index + 1} 行最低速率`}
                          aria-describedby={recommended !== null ? recommendId : undefined}
                          type="number"
                          min={0}
                          step={0.1}
                          value={row.speed}
                          placeholder="MiB/s"
                          onChange={(event) => {
                            const next = speedRows.map((item, itemIndex) =>
                              itemIndex === index
                                ? { ...item, speed: event.target.value }
                                : item,
                            );
                            commitSpeedRows(next);
                          }}
                        />
                        {recommended !== null ? (
                          <span
                            id={recommendId}
                            className="quality-speed-recommend"
                            title="按常见直播码率与余量估算，可按来源调整"
                          >
                            推荐 {recommended} MiB/s
                          </span>
                        ) : null}
                      </div>
                    </td>
                    <td>
                      <button
                        type="button"
                        className="ghost"
                        onClick={() =>
                          commitSpeedRows(
                            speedRows.filter((_row, itemIndex) => itemIndex !== index),
                          )
                        }
                      >
                        删除
                      </button>
                    </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
            <button
              type="button"
              className="ghost"
              onClick={() =>
                commitSpeedRows([...speedRows, { resolution: '', speed: '1', custom: false }])
              }
            >
              添加分辨率
            </button>
          </Field>
          <h3 className="quality-section-title">其他</h3>
          <Field
            label="同 Host 测速复用"
            tip="同 Host（scheme/host/port、账号、档位、分辨率上限、请求头与代理相同）复用首个成功测速的速率与延迟。路径不同的资源也会共享，差异可能很大，仅作单轮启发式加速。"
            hint="仅本轮运行内生效；完整档启用 ffprobe 或 DASH 回退时不生效。默认关闭。"
          >
            <Switch
              checked={asBool(draft, 'quality.rules.host_cache')}
              onChange={(next) => update('quality.rules.host_cache', next)}
              label="同 Host 测速复用"
            />
          </Field>
          <Field
            label="手工频道隐藏宽限"
            tip="只对参与质量检测且开启失败隐藏的手工频道生效。失败后超过该时长才从订阅隐藏。同步源频道立即移出。"
            hint="秒，0 = 立即隐藏，最多 86400"
          >
            <NumberInput
              min={0}
              max={86400}
              value={asNumber(draft, 'quality.stale_keep_secs')}
              onChange={(value) => update('quality.stale_keep_secs', value)}
            />
          </Field>
        </div>
      </div>
      <div className="card">
        <div className="card-head">
          <div className="card-head-text">
            <h2>分辨率探测</h2>
            <span className="muted">只在完整档生效；读取切片开头，用 ffprobe 识别分辨率</span>
          </div>
        </div>
        <div className="fields">
          <Field
            label="启用分辨率识别"
            tip="只在完整档生效。需要机器上已安装 ffprobe。关闭或未安装时，分辨率保持未知，判定使用兜底速率。"
          >
            <Switch
              checked={asBool(draft, 'quality.ffprobe')}
              onChange={(next) => update('quality.ffprobe', next)}
              label="启用分辨率识别"
            />
          </Field>
          <Field
            label="单次超时"
            tip="一次 ffprobe 识别的总超时。超时后结束进程，分辨率保持未知，不记探测错误。"
            hint="秒，1–30"
          >
            <NumberInput
              min={1}
              max={30}
              value={asNumber(draft, 'quality.ffprobe_timeout_secs')}
              onChange={(value) => update('quality.ffprobe_timeout_secs', value)}
            />
          </Field>
          <Field
            label="并发"
            tip="ffprobe 子进程并发数。超过上限时排队；等待超时只跳过本次识别。"
            hint="1–4"
          >
            <NumberInput
              min={1}
              max={4}
              value={asNumber(draft, 'quality.probe_concurrency')}
              onChange={(value) => update('quality.probe_concurrency', value)}
            />
          </Field>
          <Field
            label="单轮上限"
            tip="一次校验运行最多尝试多少次 ffprobe。失败的尝试也计数。达到上限后，其余频道跳过识别。"
            hint="0 = 不限制"
          >
            <NumberInput
              min={0}
              value={asNumber(draft, 'quality.max_ffprobe_per_run')}
              onChange={(value) => update('quality.max_ffprobe_per_run', value)}
            />
          </Field>
          <Field
            label="最低测速门槛"
            tip="实测速率达到该值才运行 ffprobe。低于门槛不识别，避免慢源额外消耗流量。"
            hint="MiB/s，0 = 不限制"
          >
            <NumberInput
              min={0}
              step={0.1}
              value={asNumber(draft, 'quality.ffprobe_min_speed_mib')}
              onChange={(value) => update('quality.ffprobe_min_speed_mib', value)}
            />
          </Field>
          <Field
            label="采样大小"
            tip="从切片开头最多采集并送给 ffprobe 的字节数。字节经标准输入传入，不下载整段切片。"
            hint="KiB，64–2048"
          >
            <NumberInput
              min={64}
              max={2048}
              value={asNumber(draft, 'quality.ffprobe_sample_kb')}
              onChange={(value) => update('quality.ffprobe_sample_kb', value)}
            />
          </Field>
        </div>
        {status && !status.ffprobe.installed ? (
          <div className="hint">未安装 ffprobe。分辨率识别不可用，规则会使用兜底速率。</div>
        ) : null}
        {status && status.ffprobe.installed && !status.ffprobe.enabled ? (
          <div className="hint">开启后，完整档会读取切片开头识别分辨率。</div>
        ) : null}
      </div>
      <div className="card">
        <div className="card-head">
          <div className="card-head-text">
            <h2>安全阀</h2>
            <span className="muted">一次运行移出过多时暂停成员变更</span>
          </div>
        </div>
        <div className="fields">
          <Field
            label="启用安全阀"
            tip="一轮移出过多时暂停成员变更，防止批量误删。"
          >
            <Switch
              checked={asBool(draft, 'quality.guard_enabled')}
              onChange={(next) => update('quality.guard_enabled', next)}
              label="启用安全阀"
            />
          </Field>
          <Field
            label="最大移出比例"
            tip="移出数 ÷ 已测数达到该比例时触发安全阀。"
            hint="0 到 1，如 0.5 表示 50%"
          >
            <NumberInput
              min={0.01}
              max={1}
              step={0.01}
              value={asNumber(draft, 'quality.max_remove_ratio')}
              onChange={(value) => update('quality.max_remove_ratio', value)}
            />
          </Field>
          <Field
            label="最小移出个数"
            tip="移出数低于该值不触发。小范围会按已测数自适应下调。"
            hint="1–100000"
          >
            <NumberInput
              min={1}
              max={100000}
              value={asNumber(draft, 'quality.min_remove_count')}
              onChange={(value) => update('quality.min_remove_count', value)}
            />
          </Field>
          <Field
            label="结果保留天数"
            tip="非准入结果保留多久。0 = 不自动清理。"
            hint="0 = 不自动清理"
          >
            <NumberInput
              min={0}
              max={3650}
              value={asNumber(draft, 'quality.result_retention_days')}
              onChange={(value) => update('quality.result_retention_days', value)}
            />
          </Field>
        </div>
      </div>
      <Card
        title="覆盖与免检"
        note="免检按就近覆盖：频道 > 源频道 > 分组 > 源分组 > 源。更具体层级优先。源频道免检按地址生效；地址变化后需要重新设置。"
        actions={
          <button
            type="button"
            className="ghost"
            title="手动检测订阅源、上游分组或源频道"
            disabled={busy !== ''}
            onClick={() => setDetect({})}
          >
            手动检测
          </button>
        }
      >
        {overrideRows.length === 0 ? (
          <Empty text="还没有覆盖或免检设置。到订阅源或分组页勾选频道。" icon="settings" />
        ) : (
          <table className="table">
            <thead>
              <tr>
                <th>范围</th>
                <th>对象</th>
                <th>质量检测</th>
                <th>阈值摘要</th>
                <th>来源</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              {overrideRows.map((row) => (
                <tr key={row.key}>
                  <td>{row.scope}</td>
                  <td dir="auto">{row.target}</td>
                  <td>{row.mode}</td>
                  <td>{row.thresholds}</td>
                  <td>{row.layer}</td>
                  <td>
                    {row.detect ? (
                      <button
                        type="button"
                        className="chip"
                        title="手动检测这个范围（使用已保存的配置）"
                        onClick={() => setDetect(row.detect ?? null)}
                      >
                        检测
                      </button>
                    ) : row.detectHint ? (
                      <button
                        type="button"
                        className="chip"
                        disabled
                        title={row.detectHint}
                        aria-label={`检测不可用：${row.detectHint}`}
                      >
                        检测
                      </button>
                    ) : (
                      '—'
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </Card>
      {dirty ? (
        <div
          className="quality-save-bar"
          role="region"
          aria-label="未保存的规则更改"
        >
          <div className="quality-save-text">
            <Badge tone="warn">未保存</Badge>
            <span>规则更改尚未生效。</span>
          </div>
          <div className="card-actions">
            <button
              className="ghost"
              onClick={() => setConfirmDiscard(true)}
              disabled={busy !== ''}
            >
              放弃更改
            </button>
            <button onClick={() => void save()} disabled={busy !== ''}>
              {busy === 'save' ? '保存中…' : '保存规则'}
            </button>
          </div>
        </div>
      ) : null}
      {confirmDiscard ? (
        <Confirm
          title="放弃未保存的更改？"
          text="将重新读取已保存的规则。未保存的更改会丢失。"
          confirmText="放弃更改"
          onCancel={() => setConfirmDiscard(false)}
          onConfirm={() => void discard()}
        />
      ) : null}
      {detect ? (
        <ManualDetectModal
          sources={sourceOptions}
          scopeTargets={scopeTargets}
          initialSourceId={detect.sourceId ?? ''}
          initialScope={detect.scope}
          initialGroup={detect.group ?? ''}
          initialKey={detect.key ?? ''}
          onClose={() => setDetect(null)}
          onResult={(success, message) => (success ? ok(message) : err(message))}
          onQueued={onQueued}
        />
      ) : null}
    </>
  );
}

/** 结果标签。 */
function ResultsTab({
  running,
  enabled,
  run,
  onRun,
  initialGid,
  initialCid,
  initialSourceId,
  initialAction,
  initialReason,
  initialQuery,
}: {
  running: boolean;
  enabled: boolean;
  run: QualityRun | null;
  onRun: () => void;
  initialGid: string;
  initialCid: string;
  initialSourceId: string;
  initialAction: string;
  initialReason: string;
  initialQuery: string;
}) {
  const { node, ok, err } = useToast();
  const [filters, setFilters] = useState({
    source_id: initialSourceId,
    gid: initialGid,
    cid: initialCid,
    action: initialAction,
    reason: initialReason,
    q: initialQuery,
  });
  const [debouncedQ, setDebouncedQ] = useState(initialQuery);
  const [limit, setLimit] = useState(100);
  const [offset, setOffset] = useState(0);
  const [data, setData] = useState<{ total: number; items: QualityResult[] } | null>(null);
  /** 首次读取结果；已有数据后的筛选与翻页保留表格。 */
  const [loading, setLoading] = useState(true);
  const [groups, setGroups] = useState<{ id: string; name: string }[]>([]);
  const [sources, setSources] = useState<{ id: string; name: string }[]>([]);
  /** 频道地址；键为 `gid/cid`。旧结果没有地址时用它回退。 */
  const [channelUrls, setChannelUrls] = useState<Record<string, string>>({});
  const [detail, setDetail] = useState<QualityResult | null>(null);
  const [rerun, setRerun] = useState<QualityResult | null>(null);
  const [rerunBypassCache, setRerunBypassCache] = useState(true);
  /** 免检频道键 `gid/cid`。免检频道不能手动重新校验。 */
  const [exemptKeys, setExemptKeys] = useState<Set<string>>(new Set());
  const requestSeq = useRef(0);

  useEffect(() => {
    let active = true;
    const loadExemptions = () => {
      fetchQualityExemptions()
        .then((body) => {
          if (!active) return;
          setExemptKeys(
            new Set((body.items ?? []).map((item) => `${item.gid}/${item.cid}`)),
          );
        })
        .catch(() => {
          // 读取失败时保留上次结果。
        });
    };
    loadExemptions();
    window.addEventListener('tv-buddy:quality-changed', loadExemptions);
    return () => {
      active = false;
      window.removeEventListener('tv-buddy:quality-changed', loadExemptions);
    };
  }, []);

  const isExempt = (item: QualityResult) => exemptKeys.has(`${item.gid}/${item.cid}`);

  useEffect(() => {
    setFilters({
      source_id: initialSourceId,
      gid: initialGid,
      cid: initialCid,
      action: initialAction,
      reason: initialReason,
      q: initialQuery,
    });
    setDebouncedQ(initialQuery);
    setOffset(0);
  }, [
    initialGid,
    initialCid,
    initialSourceId,
    initialAction,
    initialReason,
    initialQuery,
  ]);

  // 搜索输入防抖。每敲一个字都请求接口会浪费流量。
  useEffect(() => {
    const timer = window.setTimeout(() => setDebouncedQ(filters.q), 250);
    return () => window.clearTimeout(timer);
  }, [filters.q]);

  // 请求只用防抖后的搜索词；其它筛选立即生效。
  const appliedFilters = useMemo(
    () => ({ ...filters, q: debouncedQ }),
    [
      filters.source_id,
      filters.gid,
      filters.cid,
      filters.action,
      filters.reason,
      debouncedQ,
    ],
  );

  // 筛选写入地址栏，刷新、复制链接与返回时都能恢复。
  useEffect(() => {
    window.history.replaceState(null, '', routeHash({ tab: 'results', ...filters }));
  }, [filters]);

  useEffect(() => {
    void api<Cfg>('GET', '/config')
      .then((config) => {
        const rawGroups = Array.isArray(config.groups) ? (config.groups as Cfg[]) : [];
        setGroups(
          rawGroups.map((group) => ({
            id: String(group.id ?? ''),
            name: String(group.name || group.id || ''),
          })),
        );
        const playlist = (config.playlist ?? {}) as Cfg;
        const rawSources = Array.isArray(playlist.sources)
          ? (playlist.sources as Cfg[])
          : [];
        setSources(
          rawSources
            .filter((source) => source.mode === 'sync')
            .map((source) => ({
              id: String(source.id ?? ''),
              name: String(source.name || source.id || ''),
            })),
        );
        const urls: Record<string, string> = {};
        for (const group of rawGroups) {
          const gid = String(group.id ?? '');
          const channels = Array.isArray(group.channels)
            ? (group.channels as Cfg[])
            : [];
          for (const channel of channels) {
            const cid = String(channel.id ?? '');
            const url = String(channel.url ?? '');
            if (gid && cid && url) urls[`${gid}/${cid}`] = url;
          }
        }
        setChannelUrls(urls);
      })
      .catch(() => {
        // 过滤选项取不到不影响结果列表。
      });
  }, []);

  const load = useCallback(async () => {
    const seq = ++requestSeq.current;
    setLoading(true);
    try {
      const body = await fetchQualityResults({
        ...appliedFilters,
        limit,
        offset,
      });
      if (seq === requestSeq.current) setData(body);
    } catch (error) {
      if (seq === requestSeq.current) {
        err(error instanceof Error ? error.message : String(error));
      }
    } finally {
      if (seq === requestSeq.current) setLoading(false);
    }
  }, [appliedFilters, err, limit, offset]);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    if (!running) return;
    const timer = window.setInterval(() => void load(), 2000);
    return () => window.clearInterval(timer);
  }, [load, running]);

  const sourceName = (id: string) =>
    sources.find((source) => source.id === id)?.name ?? (id || '手工');

  /** 结果地址。新结果自带地址；旧结果按 gid/cid 从配置回退。 */
  const channelUrl = (item: QualityResult) =>
    item.url || channelUrls[`${item.gid}/${item.cid}`] || '';

  const copyChannelUrl = async (item: QualityResult) => {
    const url = channelUrl(item);
    if (!url) {
      err('没有记录地址');
      return;
    }
    if (await copyText(url)) ok('地址已复制');
    else err('复制失败，请手动选取');
  };

  const filtered =
    filters.source_id !== '' ||
    filters.gid !== '' ||
    filters.cid !== '' ||
    filters.action !== '' ||
    filters.reason !== '' ||
    filters.q.trim() !== '';

  const setFilter = (key: keyof typeof filters, value: string) => {
    setFilters((prev) => ({ ...prev, [key]: value }));
    setOffset(0);
  };

  const clearFilters = () => {
    setFilters({ source_id: '', gid: '', cid: '', action: '', reason: '', q: '' });
    setDebouncedQ('');
    setOffset(0);
  };

  const openRerun = (item: QualityResult) => {
    setRerunBypassCache(true);
    setRerun(item);
  };

  const doRerun = async () => {
    if (!rerun) return;
    const target = rerunTarget(rerun);
    if (!target) {
      err('没有可校验的频道');
      return;
    }
    try {
      const result = await runQuality(
        target.scope === 'source_channel'
          ? {
              scope: 'source_channel',
              source: target.source,
              key: target.key,
              bypassCache: rerunBypassCache,
            }
          : {
              scope: 'channel',
              id: target.id,
              bypassCache: rerunBypassCache,
            },
      );
      ok(manualRunMessage(result));
      setRerun(null);
      await load();
      broadcastQualityChanged();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const total = data?.total ?? 0;
  const items = data?.items ?? [];
  const pageEnd = Math.min(offset + limit, total);

  if (loading && data === null) {
    return <Loading text="读取校验结果…" />;
  }

  return (
    <>
      {node}
      <Card
        title="结果"
        note={`共 ${total} 条${running ? ' · 任务进行中，自动刷新' : ''}`}
        actions={
          <button className="ghost" onClick={() => void load()}>
            <Icon name="refresh" size={14} />
            刷新
          </button>
        }
      >
        {run?.truncated && run.phase !== 'cancelled' ? (
          <div className="msg warn">
            本轮未覆盖 {run.remaining} 个频道。未覆盖频道显示上次结果；下一轮优先。
          </div>
        ) : null}
        <div className="filter-bar quality-filters">
          <input
            className="search"
            value={filters.q}
            aria-label="搜索频道名或 ID"
            placeholder="搜索频道名或 ID"
            onChange={(event) => setFilter('q', event.target.value)}
          />
          <Select
            ariaLabel="来源筛选"
            value={filters.source_id}
            compact
            options={[
              { value: '', label: '全部来源' },
              ...sources.map((source) => ({ value: source.id, label: source.name })),
            ]}
            onChange={(next) => setFilter('source_id', next)}
          />
          <Select
            ariaLabel="分组筛选"
            value={filters.gid}
            compact
            options={[
              { value: '', label: '全部分组' },
              ...groups.map((group) => ({ value: group.id, label: group.name })),
            ]}
            onChange={(next) => setFilter('gid', next)}
          />
          <Select
            ariaLabel="动作筛选"
            value={filters.action}
            compact
            options={[
              { value: '', label: '全部动作' },
              { value: 'admitted', label: '已准入' },
              { value: 'rejected', label: '未准入' },
              { value: 'removed', label: '已移出' },
              { value: 'hidden', label: '失败隐藏' },
              { value: 'kept', label: '已保留' },
              { value: 'source_removed', label: '源已移除' },
              { value: 'held', label: '暂停准入' },
              { value: 'removal_paused', label: '暂停移出' },
              { value: 'skipped', label: '跳过' },
            ]}
            onChange={(next) => setFilter('action', next)}
          />
          <Select
            ariaLabel="原因筛选"
            value={filters.reason}
            compact
            options={[
              { value: '', label: '全部原因' },
              { value: 'pass', label: '合格' },
              { value: 'unreachable', label: '不可达' },
              { value: 'speed_low', label: '速率低' },
              { value: 'resolution_low', label: '分辨率低' },
              { value: 'resolution_high', label: '分辨率高' },
              { value: 'delay_high', label: '延迟高' },
              { value: 'probe_error', label: '探测错误' },
              { value: 'guard', label: '安全阀暂停' },
              { value: 'source_removed', label: '源已移除' },
            ]}
            onChange={(next) => setFilter('reason', next)}
          />
          {filters.cid ? (
            <span className="badge info quality-scope">
              频道 {filters.cid}
              <button
                type="button"
                className="icon-btn"
                aria-label="清除频道筛选"
                onClick={() => {
                  setFilter('gid', '');
                  setFilter('cid', '');
                }}
              >
                <Icon name="close" size={12} />
              </button>
            </span>
          ) : null}
          {filtered ? (
            <button className="ghost" onClick={clearFilters}>
              清除筛选
            </button>
          ) : null}
        </div>
        {items.length === 0 ? (
          <Empty
            text={
              filtered
                ? '没有匹配结果'
                : running
                  ? '正在校验，结果稍后显示'
                  : '还没有结果记录'
            }
            icon="activity"
            action={
              filtered ? (
                <button type="button" className="ghost" onClick={clearFilters}>
                  清除筛选
                </button>
              ) : running ? undefined : (
                <button type="button" onClick={onRun}>
                  立即校验
                </button>
              )
            }
          />
        ) : (
          <>
            <div className="table-wrap">
              <table
                className="table quality-results-table"
                aria-label="质量校验结果"
              >
                <thead>
                  <tr>
                    <th>频道</th>
                    <th>动作</th>
                    <th>原因</th>
                    <th>来源</th>
                    <th>目标分组</th>
                    <th className="right">延迟</th>
                    <th className="right">速率</th>
                    <th className="right">分辨率</th>
                    <th>最近测量</th>
                    <th>操作</th>
                  </tr>
                </thead>
                <tbody>
                  {items.map((item) => (
                    <tr key={item.key}>
                      <td>
                        <span className="quality-channel-cell">
                          <span className="quality-channel-name">
                            {item.name || item.cid}
                          </span>
                          <span className="cid">[{item.cid}]</span>
                          <button
                            type="button"
                            className="icon-btn quality-copy-url"
                            aria-label={`复制「${item.name || item.cid}」的地址`}
                            title="复制地址"
                            onClick={() => void copyChannelUrl(item)}
                          >
                            <Icon name="copy" size={12} />
                          </button>
                        </span>
                      </td>
                      <td>
                        <Badge tone={resultActionTone(item)}>
                          {resultActionText(item)}
                        </Badge>
                      </td>
                      <td>{REASON_LABEL[item.reason] ?? item.reason}</td>
                      <td>{item.source_id ? sourceName(item.source_id) : '手工'}</td>
                      <td>{item.target_group || '—'}</td>
                      <td className="right num">
                        {item.delay_ms === null ? '—' : `${item.delay_ms} ms`}
                      </td>
                      <td className="right num">
                        {item.speed_mib === null
                          ? '—'
                          : `${item.speed_mib.toFixed(1)} MiB/s`}
                      </td>
                      <td className="right num">{resolutionText(item.resolution)}</td>
                      <td
                        title={`判定 ${timeText(item.checked_at)} · 测量 ${timeText(
                          item.measured_at,
                        )} · ${item.cached ? '复用缓存测量' : '真实探测'}`}
                      >
                        <span className="quality-measured">
                          {relativeText(item.measured_at)}
                          {item.cached ? <Badge tone="muted">缓存</Badge> : null}
                        </span>
                      </td>
                      <td>
                        <div className="quality-row-actions">
                          <button className="chip" onClick={() => setDetail(item)}>
                            详情
                          </button>
                          <button
                            className="chip"
                            disabled={!rerunTarget(item) || isExempt(item)}
                            title={
                              !rerunTarget(item)
                                ? '没有可校验的频道'
                                : isExempt(item)
                                  ? '已免检，不参与质量检测'
                                  : undefined
                            }
                            onClick={() => openRerun(item)}
                          >
                            重新校验
                          </button>
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            <div className="quality-table-foot">
              <span className="muted">
                第 {total === 0 ? 0 : offset + 1}–{pageEnd} 条，共 {total} 条
              </span>
              <div className="quality-pager" role="group" aria-label="分页">
                <Select
                  ariaLabel="每页数量"
                  value={String(limit)}
                  compact
                  options={[
                    { value: '50', label: '50 条' },
                    { value: '100', label: '100 条' },
                    { value: '200', label: '200 条' },
                  ]}
                  onChange={(next) => {
                    setLimit(Number(next));
                    setOffset(0);
                  }}
                />
                <button
                  className="ghost"
                  disabled={offset === 0}
                  onClick={() => setOffset(Math.max(0, offset - limit))}
                >
                  上一页
                </button>
                <button
                  className="ghost"
                  disabled={pageEnd >= total}
                  onClick={() => setOffset(offset + limit)}
                >
                  下一页
                </button>
              </div>
            </div>
          </>
        )}
      </Card>
      {detail ? (
        <Modal
          title="质量结果详情"
          onClose={() => setDetail(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setDetail(null)}>
                关闭
              </button>
              <button
                className="ghost"
                disabled={!rerunTarget(detail) || isExempt(detail)}
                title={
                  !rerunTarget(detail)
                    ? '没有可校验的频道'
                    : isExempt(detail)
                      ? '已免检，不参与质量检测'
                      : undefined
                }
                onClick={() => {
                  openRerun(detail);
                  setDetail(null);
                }}
              >
                重新校验
              </button>
            </>
          }
        >
          <div className="quality-detail-head">
            <div className="quality-detail-name">
              {detail.name || detail.cid}
              <span className="cid">[{detail.cid}]</span>
            </div>
            <div className="quality-detail-badges">
              <Badge tone={resultActionTone(detail)}>
                {resultActionText(detail)}
              </Badge>
              <Badge tone="muted">
                {REASON_LABEL[detail.reason] ?? detail.reason}
              </Badge>
            </div>
          </div>
          <dl>
            <dt>来源</dt>
            <dd>{detail.source_id ? sourceName(detail.source_id) : '手工'}</dd>
            <dt>目标分组</dt>
            <dd>{detail.target_group || '—'}</dd>
            <dt>地址</dt>
            <dd>
              <span className="quality-detail-url">
                {channelUrl(detail) ? (
                  <>
                    <span className="mono">{channelUrl(detail)}</span>
                    <button
                      type="button"
                      className="icon-btn quality-copy-url"
                      aria-label="复制地址"
                      title="复制地址"
                      onClick={() => void copyChannelUrl(detail)}
                    >
                      <Icon name="copy" size={12} />
                    </button>
                  </>
                ) : (
                  '—'
                )}
              </span>
            </dd>
            <dt>最近校验</dt>
            <dd>{timeText(detail.checked_at)}</dd>
            <dt>真实测量</dt>
            <dd>{timeText(detail.measured_at)}</dd>
            <dt>缓存复用</dt>
            <dd>{detail.cached ? <Badge tone="muted">缓存</Badge> : '否（真实探测）'}</dd>
            <dt>首次失败</dt>
            <dd>{timeText(detail.first_fail_at ?? 0)}</dd>
            <dt>延迟</dt>
            <dd>{detail.delay_ms === null ? '—' : `${detail.delay_ms} ms`}</dd>
            <dt>速率</dt>
            <dd>
              {detail.speed_mib === null
                ? '—'
                : `${detail.speed_mib.toFixed(2)} MiB/s`}
            </dd>
            <dt>分辨率</dt>
            <dd>{detail.resolution || '—'}</dd>
            <dt>HTTP 状态</dt>
            <dd>{detail.http_status ?? '—'}</dd>
            <dt>地址哈希</dt>
            <dd className="mono">{detail.url_hash || '—'}</dd>
            <dt>规则哈希</dt>
            <dd className="mono">{detail.rule_hash || '—'}</dd>
          </dl>
        </Modal>
      ) : null}
      {rerun ? (
        <Confirm
          title="重新校验这个频道？"
          text={`将校验「${rerun.name || rerun.cid}」。${
            !enabled
              ? '质量已关闭，本次只测量，不改分组与订阅。'
              : rerun.scope === 'manual'
                ? '失败后按失败处理保留或从订阅隐藏，不会移出分组。'
                : rerun.sync_follow === false
                  ? '固定来源频道失败后保留在分组，不移出。'
                  : rerun.action === 'admitted'
                    ? '失败会由质量准入移出分组。'
                    : ['removed', 'rejected', 'source_removed'].includes(rerun.action)
                      ? '将重新测量并按当前规则处理，合格会恢复进分组。'
                      : '将重新测量并按当前规则更新结果。'
          }`}
          confirmText="开始校验"
          onCancel={() => setRerun(null)}
          onConfirm={() => void doRerun()}
        >
          <BypassCacheOption
            checked={rerunBypassCache}
            onChange={setRerunBypassCache}
          />
        </Confirm>
      ) : null}
    </>
  );
}

/** 来源标签。 */
function SourcesTab({ onChanged }: { onChanged: () => void }) {
  const { node, ok, err } = useToast();
  const [items, setItems] = useState<QualitySource[] | null>(null);
  const [configSources, setConfigSources] = useState<PlaylistSourceConfig[]>([]);
  const [scopeTargets, setScopeTargets] = useState<Map<string, SourceScopeTarget>>(
    () => new Map(),
  );
  /** 首次读取来源；失败时保留重试入口。 */
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState('');
  const [busy, setBusy] = useState('');
  const [gateOff, setGateOff] = useState<QualitySource | null>(null);
  const [detect, setDetect] = useState<DetectRequest | null>(null);
  const [disable, setDisable] = useState<{
    source: QualitySource;
    keep: boolean;
    remember: boolean;
    confirm: boolean;
  } | null>(null);
  const [removing, setRemoving] = useState<{
    source: QualitySource;
    keep: boolean;
    confirm: boolean;
  } | null>(null);

  const load = useCallback(async () => {
    setLoadError('');
    try {
      const [quality, playlist, config] = await Promise.all([
        fetchQualitySources(),
        fetchPlaylistSources(),
        api<Cfg>('GET', '/config').catch(() => null as Cfg | null),
      ]);
      setItems(quality.items ?? []);
      setConfigSources(playlist.sources ?? []);
      setScopeTargets(sourceScopeTargets(config, playlist.sources));
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setLoadError(message);
      err(message);
    } finally {
      setLoading(false);
    }
  }, [err]);

  useEffect(() => {
    void load();
  }, [load]);

  const change = async (message: string) => {
    ok(message);
    broadcastQualityChanged();
    onChanged();
    await load();
  };

  const toggleGate = async (item: QualitySource, next: boolean) => {
    const config = configSources.find((source) => source.id === item.id);
    if (!config) {
      err('找不到源配置');
      return;
    }
    setBusy(`gate-${item.id}`);
    try {
      const quality = { ...(config.quality ?? {}), enabled: next };
      await updatePlaylistSource(item.id, { ...config, quality });
      await change(next ? '源级门控已开启（本源默认）' : '源级门控已关闭（本源默认）');
      setGateOff(null);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
    }
  };

  const sync = async (item: QualitySource) => {
    setBusy(`sync-${item.id}`);
    try {
      await syncPlaylistSource(item.id);
      ok('已排入同步');
      broadcastQualityChanged();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
    }
  };

  const enable = async (item: QualitySource) => {
    setBusy(`enable-${item.id}`);
    try {
      await enableQualitySource(item.id);
      await change('源已启用');
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
    }
  };

  const doDisable = async () => {
    if (!disable) return;
    setBusy(`disable-${disable.source.id}`);
    try {
      await disableQualitySource(disable.source.id, disable.keep);
      if (disable.keep && disable.remember) {
        localStorage.setItem('tv_buddy_quality_disable_keep', '1');
      } else if (!disable.keep) {
        localStorage.removeItem('tv_buddy_quality_disable_keep');
      }
      setDisable(null);
      await change(
        disable.keep ? '源已停用，频道保留在分组' : '源已停用，频道已移出分组',
      );
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
    }
  };

  const doRemove = async () => {
    if (!removing) return;
    setBusy(`remove-${removing.source.id}`);
    try {
      await deleteQualitySource(removing.source.id, removing.keep);
      setRemoving(null);
      await change(removing.keep ? '源已删除，频道转为本地频道' : '源已删除，频道已移出分组');
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
    }
  };

  if (loading) return <Loading text="读取质量来源…" />;

  if (!items) {
    return (
      <>
        <div className="card">
          <Empty
            icon="close"
            text={loadError ? `读取来源失败：${loadError}` : '读取来源失败。'}
            action={
              <button className="ghost" onClick={() => void load()}>
                <Icon name="refresh" size={14} />
                重试
              </button>
            }
          />
        </div>
        {node}
      </>
    );
  }

  const aggregates = configSources.filter((source) => source.mode !== 'sync');

  return (
    <>
      {node}
      <div className="card">
        <div className="card-head">
          <div className="card-head-text">
            <h2>同步源</h2>
            <span className="muted">只列托管源；关闭门控后由同步直接管理频道</span>
          </div>
          <div className="card-actions">
            <button className="ghost" onClick={() => void load()}>
              <Icon name="refresh" size={14} />
              刷新
            </button>
          </div>
        </div>
        {items.length === 0 ? (
          <Empty
            text="没有同步来源"
            icon="subs"
            action={
              <button
                type="button"
                className="ghost"
                onClick={() => {
                  window.location.hash = '#/subs';
                }}
              >
                前往订阅源
              </button>
            }
          />
        ) : (
          <div className="table-wrap">
            <table
              className="table quality-sources-table"
              aria-label="同步源质量门控状态"
            >
              <thead>
                <tr>
                  <th>来源</th>
                  <th>状态</th>
                  <th title="只表示源级默认；更具体的分组或频道可覆盖">源级门控</th>
                  <th>最近阶段</th>
                  <th className="right">准入</th>
                  <th className="right">移出</th>
                  <th className="right">移出率</th>
                  <th>操作</th>
                </tr>
              </thead>
              <tbody>
                {items.map((item) => (
                  <tr key={item.id}>
                    <td>
                      <div className="quality-source-name">{item.name || item.id}</div>
                      <span className="cid">[{item.id}]</span>
                      {item.error ? (
                        <div className="hint quality-source-error" title={item.error}>
                          {item.error}
                        </div>
                      ) : null}
                    </td>
                    <td>
                      <div className="quality-source-badges">
                        <Badge tone={item.enabled ? 'ok' : 'muted'}>
                          {item.enabled ? '已启用' : '已停用'}
                        </Badge>
                        {item.paused ? <Badge tone="warn">本轮暂停</Badge> : null}
                        {item.truncated ? <Badge tone="info">下轮继续</Badge> : null}
                        {item.error ? <Badge tone="danger">抓取错误</Badge> : null}
                      </div>
                    </td>
                    <td>
                      <Switch
                        checked={item.gate_enabled}
                        disabled={busy !== ''}
                        label={`${item.name || item.id} 门控`}
                        onChange={(next) =>
                          next ? void toggleGate(item, true) : setGateOff(item)
                        }
                      />
                    </td>
                    <td>
                      <div>{sourcePhaseText(item.phase)}</div>
                      <div className="hint">
                        {item.last_at ? timeText(item.last_at) : '尚未同步'}
                        {item.truncated
                          ? `；本轮准入 ${item.admitted}，剩余 ${item.remaining} 个下一轮继续`
                          : ''}
                        {item.paused
                          ? `；${PAUSE_LABEL[item.pause_reason] ?? '本轮已暂停'}`
                          : ''}
                      </div>
                    </td>
                    <td className="right num">{item.channels}</td>
                    <td className="right num">{item.removed}</td>
                    <td
                      className="right num"
                      title={
                        item.tested > 0
                          ? `最近一轮已测 ${item.tested} 个`
                          : undefined
                      }
                    >
                      {item.tested > 0
                        ? `${((item.removed / item.tested) * 100).toFixed(0)}%`
                        : '—'}
                    </td>
                    <td>
                      <div className="quality-row-actions">
                        <button
                          type="button"
                          className="chip"
                          disabled={busy !== '' || !item.enabled}
                          title={
                            item.enabled
                              ? '手动检测这个源、上游分组或源频道'
                              : '源已停用，无法手动检测'
                          }
                          onClick={() =>
                            setDetect({ sourceId: item.id, scope: 'source' })
                          }
                        >
                          检测
                        </button>
                        <button
                          className="chip"
                          disabled={busy !== '' || !item.enabled}
                          title="按当前规则同步这个源"
                          onClick={() => void sync(item)}
                        >
                          立即同步
                        </button>
                        {item.enabled ? (
                          <button
                            className="chip"
                            disabled={busy !== ''}
                            title="停用这个源"
                            onClick={() => {
                              let remember = false;
                              try {
                                remember =
                                  localStorage.getItem(
                                    'tv_buddy_quality_disable_keep',
                                  ) === '1';
                              } catch {
                                // 隐私模式下读写失败时按未记住处理。
                              }
                              setDisable({
                                source: item,
                                keep: true,
                                remember,
                                confirm: false,
                              });
                            }}
                          >
                            停用
                          </button>
                        ) : (
                          <button
                            className="chip"
                            disabled={busy !== ''}
                            title="启用这个源"
                            onClick={() => void enable(item)}
                          >
                            启用
                          </button>
                        )}
                        <button
                          className="chip"
                          title="到订阅源页编辑这个源"
                          onClick={() => {
                            window.location.hash = `#/subs/${encodeURIComponent(item.id)}`;
                          }}
                        >
                          编辑
                        </button>
                        <button
                          className="chip danger-text"
                          disabled={busy !== ''}
                          title="删除这个源"
                          onClick={() =>
                            setRemoving({ source: item, keep: true, confirm: false })
                          }
                        >
                          删除
                        </button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
      {aggregates.length > 0 ? (
        <div className="card">
          <details>
            <summary>聚合源不参与准入（{aggregates.length} 个）</summary>
            <p className="hint">
              聚合源只在生成总清单时拼接内容，没有成员同步与质量门控。
            </p>
            <ul>
              {aggregates.map((source) => (
                <li key={source.id}>{source.name || source.id}</li>
              ))}
            </ul>
          </details>
        </div>
      ) : null}
      {gateOff ? (
        <Confirm
          title="关闭门控？"
          text="关闭后，新频道不再校验，已准入频道不再周期移出。频道由同步直接管理。"
          confirmText="关闭门控"
          onCancel={() => setGateOff(null)}
          onConfirm={() => void toggleGate(gateOff, false)}
        />
      ) : null}
      {disable ? (
        <Modal
          title={`停用源「${disable.source.name || disable.source.id}」`}
          onClose={() => setDisable(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setDisable(null)}>
                取消
              </button>
              <button
                disabled={busy !== ''}
                onClick={() => {
                  if (disable.confirm || disable.keep) {
                    void doDisable();
                  } else {
                    setDisable({ ...disable, confirm: true });
                  }
                }}
              >
                {disable.confirm ? '确认移出' : '停用'}
              </button>
            </>
          }
        >
          {disable.confirm ? (
            <p>
              将移出 {disable.source.channels} 个频道。移出后不会自动恢复。
            </p>
          ) : (
            <>
              <p>停用后停止同步，并暂停该源的质量校验。</p>
              <div className="section-title">已准入频道</div>
              <label className="check">
                <input
                  type="radio"
                  checked={disable.keep}
                  onChange={() => setDisable({ ...disable, keep: true })}
                />
                <span>保留在分组（推荐）</span>
              </label>
              <label className="check">
                <input
                  type="radio"
                  checked={!disable.keep}
                  onChange={() => setDisable({ ...disable, keep: false })}
                />
                <span>同时移出分组</span>
              </label>
              <label className="check">
                <input
                  type="checkbox"
                  checked={disable.remember}
                  disabled={!disable.keep}
                  onChange={(event) =>
                    setDisable({ ...disable, remember: event.target.checked })
                  }
                />
                <span>记住我的选择（只记住保留）</span>
              </label>
            </>
          )}
        </Modal>
      ) : null}
      {removing ? (
        <Modal
          title={`删除源「${removing.source.name || removing.source.id}」`}
          onClose={() => setRemoving(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setRemoving(null)}>
                取消
              </button>
              <button
                disabled={busy !== ''}
                onClick={() => {
                  if (removing.confirm || removing.keep) {
                    void doRemove();
                  } else {
                    setRemoving({ ...removing, confirm: true });
                  }
                }}
              >
                {removing.confirm ? '确认删除并移出' : '删除'}
              </button>
            </>
          }
        >
          {removing.confirm ? (
            <p>
              将移出 {removing.source.channels} 个频道。删除后无法恢复源配置，频道不会自动恢复。
            </p>
          ) : (
            <>
              <p>删除后无法恢复源配置。</p>
              <div className="section-title">已准入频道</div>
              <label className="check">
                <input
                  type="radio"
                  checked={removing.keep}
                  onChange={() => setRemoving({ ...removing, keep: true })}
                />
                <span>保留为本地频道（推荐）</span>
              </label>
              <label className="check">
                <input
                  type="radio"
                  checked={!removing.keep}
                  onChange={() => setRemoving({ ...removing, keep: false })}
                />
                <span>随源删除</span>
              </label>
            </>
          )}
        </Modal>
      ) : null}
      {detect ? (
        <ManualDetectModal
          sources={items.map((item) => ({
            id: item.id,
            name: item.name || item.id,
          }))}
          scopeTargets={scopeTargets}
          initialSourceId={detect.sourceId ?? ''}
          initialScope={detect.scope}
          initialGroup={detect.group ?? ''}
          initialKey={detect.key ?? ''}
          onClose={() => setDetect(null)}
          onResult={(success, message) => (success ? ok(message) : err(message))}
          onQueued={onChanged}
        />
      ) : null}
    </>
  );
}

/** 质量校验页。 */
export function QualityPage({
  onDirtyChange,
}: {
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const { node, ok, err } = useToast();
  const [route, setRoute] = useState<QualityRoute>(() => qualityRoute());
  const [tab, setTab] = useState<Tab>(route.tab);
  const [status, setStatus] = useState<QualityStatus | null>(null);
  /** 首次读取状态失败时给出重试入口，避免加载占位一直转。 */
  const [statusError, setStatusError] = useState('');
  const [busy, setBusy] = useState('');
  const [confirmCancel, setConfirmCancel] = useState(false);
  const [confirmRun, setConfirmRun] = useState(false);
  const [runBypassCache, setRunBypassCache] = useState(true);
  const [rulesDirty, setRulesDirty] = useState(false);
  const [rulesFocus, setRulesFocus] = useState<RulesFocus | null>(null);
  const [pendingRoute, setPendingRoute] = useState<QualityRoute | null>(null);
  const rulesDirtyRef = useRef(false);
  const tabRef = useRef(tab);
  const routeRef = useRef(route);

  const clearRulesFocus = useCallback(() => setRulesFocus(null), []);

  const markRulesDirty = useCallback((dirty: boolean) => {
    rulesDirtyRef.current = dirty;
    setRulesDirty(dirty);
  }, []);

  useEffect(() => {
    tabRef.current = tab;
  }, [tab]);

  useEffect(() => {
    routeRef.current = route;
  }, [route]);

  // 把未保存状态交给外层导航，切分区前先确认。
  useEffect(() => {
    onDirtyChange?.(rulesDirty);
  }, [onDirtyChange, rulesDirty]);

  const applyRoute = useCallback(
    (next: QualityRoute, focus: RulesFocus | null = null) => {
      tabRef.current = next.tab;
      routeRef.current = next;
      setRoute(next);
      setTab(next.tab);
      setRulesFocus(next.tab === 'rules' ? focus : null);
      const target = routeHash(next);
      if (window.location.hash !== target) {
        window.history.replaceState(null, '', target);
      }
    },
    [],
  );

  /** 切标签。规则页有未保存修改时先确认。 */
  const requestTab = useCallback(
    (next: Tab, focus: RulesFocus | null = null) => {
      if (next === tabRef.current) {
        if (next === 'rules' && focus) setRulesFocus(focus);
        return;
      }
      const nextRoute = emptyRoute(next);
      if (tabRef.current === 'rules' && rulesDirtyRef.current) {
        setPendingRoute(nextRoute);
        return;
      }
      applyRoute(nextRoute, next === 'rules' ? focus : null);
    },
    [applyRoute],
  );

  /** 打开结果页，可带筛选。规则页有未保存修改时先确认。 */
  const openResults = useCallback(
    (params: Partial<QualityRoute> = {}) => {
      const nextRoute: QualityRoute = {
        ...emptyRoute('results'),
        ...params,
        tab: 'results',
      };
      if (tabRef.current === 'rules' && rulesDirtyRef.current) {
        setPendingRoute(nextRoute);
        return;
      }
      applyRoute(nextRoute);
    },
    [applyRoute],
  );

  // 浏览器前进/后退：规则页有未保存修改时先确认。
  useEffect(() => {
    const onHash = (event: HashChangeEvent) => {
      const nextHash = new URL(event.newURL).hash;
      // 切到别的分区时由面板的导航守卫处理，这里只管质量页内部。
      if (!nextHash.startsWith('#/quality')) return;
      const next = qualityRoute(nextHash);
      if (
        tabRef.current === 'rules' &&
        next.tab !== 'rules' &&
        rulesDirtyRef.current
      ) {
        window.history.replaceState(
          null,
          '',
          routeHash({ ...routeRef.current, tab: 'rules' }),
        );
        setPendingRoute(next);
        return;
      }
      setRoute(next);
      setTab(next.tab);
      setRulesFocus(null);
    };
    window.addEventListener('hashchange', onHash);
    return () => window.removeEventListener('hashchange', onHash);
  }, []);

  // 关闭或刷新页面时提示未保存的规则。
  useEffect(() => {
    if (!rulesDirty) return;
    const onBeforeUnload = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = '';
    };
    window.addEventListener('beforeunload', onBeforeUnload);
    return () => window.removeEventListener('beforeunload', onBeforeUnload);
  }, [rulesDirty]);

  const discardAndGo = () => {
    const next = pendingRoute;
    setPendingRoute(null);
    markRulesDirty(false);
    if (next) applyRoute(next);
  };

  const load = useCallback(async () => {
    try {
      setStatus(await fetchQualityStatus());
      setStatusError('');
    } catch (error) {
      // 轮询失败时只记录，页面用错误卡提示；不每隔 10 秒弹一次 toast。
      setStatusError(error instanceof Error ? error.message : String(error));
    }
  }, []);

  useEffect(() => {
    void load();
    const timer = window.setInterval(() => void load(), status?.running ? 2000 : 10000);
    return () => window.clearInterval(timer);
  }, [load, status?.running]);

  const openRunConfirm = () => {
    setRunBypassCache(true);
    setConfirmRun(true);
  };

  const run = async () => {
    setBusy('run');
    try {
      const result = await runQuality({
        scope: 'all',
        bypassCache: runBypassCache,
      });
      ok(manualRunMessage(result));
      await load();
      broadcastQualityChanged();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
    }
  };

  const cancel = async () => {
    const runId = status?.running ? status.run?.run_id : undefined;
    if (!runId) {
      // 运行可能在确认框打开期间结束；不发送无目标取消请求。
      ok('当前没有可取消的任务');
      setConfirmCancel(false);
      await load();
      return;
    }
    setBusy('cancel');
    try {
      const result = await cancelQuality(runId);
      ok(result.running ? '取消中，已完成的结果保留' : '当前没有可取消的任务');
      await load();
      broadcastQualityChanged();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy('');
      setConfirmCancel(false);
    }
  };

  const onTabKeyDown = (
    event: React.KeyboardEvent<HTMLButtonElement>,
    index: number,
  ) => {
    let nextIndex = -1;
    if (event.key === 'ArrowRight') nextIndex = (index + 1) % TABS.length;
    else if (event.key === 'ArrowLeft') {
      nextIndex = (index - 1 + TABS.length) % TABS.length;
    } else if (event.key === 'Home') nextIndex = 0;
    else if (event.key === 'End') nextIndex = TABS.length - 1;
    if (nextIndex < 0) return;
    event.preventDefault();
    const next = TABS[nextIndex][0];
    const blocked =
      tabRef.current === 'rules' && rulesDirtyRef.current && next !== 'rules';
    requestTab(next);
    if (!blocked) {
      window.requestAnimationFrame(() => {
        document.getElementById(`quality-tab-${next}`)?.focus();
      });
    }
  };

  return (
    <>
      {node}
      <PageHead
        icon="activity"
        title="质量校验"
        sub="同步源按质量准入；手工频道按失败处理保留或隐藏。"
        help="所有质量接口仅管理员可用。结果只记录哈希与指标，不保存完整地址。"
      >
        <button
          className="ghost"
          onClick={() => void load()}
          disabled={busy !== ''}
          title="重新读取质量状态"
        >
          <Icon name="refresh" size={14} />
          刷新状态
        </button>
        <button
          onClick={openRunConfirm}
          disabled={busy !== '' || status?.running || status === null}
        >
          {status?.running
            ? '校验进行中'
            : busy === 'run'
              ? '已排入…'
              : '立即校验'}
        </button>
      </PageHead>
      {status === null ? (
        statusError ? (
          <div className="card">
            <Empty
              icon="close"
              text={`读取质量状态失败：${statusError}`}
              action={
                <button className="ghost" onClick={() => void load()}>
                  <Icon name="refresh" size={14} />
                  重试
                </button>
              }
            />
          </div>
        ) : (
          <Loading text="读取质量状态…" />
        )
      ) : (
        <>
      <QualityStatusBar
        status={status}
        busy={busy !== ''}
        onOpenOverview={() => requestTab('overview')}
        onCancel={() => setConfirmCancel(true)}
      />
      <div className="tabs" role="tablist" aria-label="质量校验视图">
        {TABS.map(([id, label], index) => (
          <button
            key={id}
            id={`quality-tab-${id}`}
            role="tab"
            aria-selected={tab === id}
            aria-controls="quality-panel"
            tabIndex={tab === id ? 0 : -1}
            className={tab === id ? 'tab active' : 'tab'}
            onClick={() => requestTab(id)}
            onKeyDown={(event) => onTabKeyDown(event, index)}
          >
            {label}
            {id === 'rules' && rulesDirty ? (
              <>
                <span className="tab-dot" aria-hidden="true" />
                <span className="sr-only">有未保存的更改</span>
              </>
            ) : null}
          </button>
        ))}
      </div>
      <div
        className="quality-panel"
        role="tabpanel"
        id="quality-panel"
        aria-labelledby={`quality-tab-${tab}`}
      >
        {tab === 'overview' && (
          <OverviewTab
            status={status}
            onRun={openRunConfirm}
            onOpenRules={() => requestTab('rules')}
            onOpenCache={() => requestTab('rules', 'cache')}
            onOpenSources={() => requestTab('sources')}
            onOpenResults={openResults}
          />
        )}
        {tab === 'rules' && (
          <RulesTab
            status={status}
            focus={rulesFocus}
            onFocusDone={clearRulesFocus}
            onOpenOverview={() => requestTab('overview')}
            onSaved={() => void load()}
            onQueued={() => void load()}
            onDirtyChange={markRulesDirty}
          />
        )}
        {tab === 'results' && (
          <ResultsTab
            running={status?.running === true}
            enabled={status?.enabled === true}
            run={status?.run ?? null}
            onRun={openRunConfirm}
            initialGid={route.gid}
            initialCid={route.cid}
            initialSourceId={route.source_id}
            initialAction={route.action}
            initialReason={route.reason}
            initialQuery={route.q}
          />
        )}
        {tab === 'sources' && <SourcesTab onChanged={() => void load()} />}
      </div>
        </>
      )}
      {confirmRun ? (
        <Confirm
          title="立即校验全部频道？"
          text={
            status?.enabled
              ? '启用状态下，校验失败的同步频道会由质量准入移出分组；手工频道不会移出，只会按失败处理保留或从订阅隐藏。已移出的同步频道需要重新同步源才能恢复。'
              : '质量校验已停用。本次只测量，不改变分组与订阅。免检频道不会被测量。'
          }
          confirmText="开始校验"
          onCancel={() => setConfirmRun(false)}
          onConfirm={() => {
            setConfirmRun(false);
            void run();
          }}
        >
          <BypassCacheOption
            checked={runBypassCache}
            onChange={setRunBypassCache}
          />
        </Confirm>
      ) : null}
      {confirmCancel ? (
        <Confirm
          title="取消当前质量任务？"
          text="已提交的准入与移出不会回滚。未开始的频道保留上次结果，并在完成后显示未覆盖数量。"
          confirmText="取消任务"
          busy={busy === 'cancel'}
          onCancel={() => setConfirmCancel(false)}
          onConfirm={() => void cancel()}
        />
      ) : null}
      {pendingRoute ? (
        <Confirm
          title="离开规则页？"
          text="当前有未保存的规则更改。离开后这些更改会丢失。"
          confirmText="放弃更改并离开"
          onCancel={() => setPendingRoute(null)}
          onConfirm={discardAndGo}
        />
      ) : null}
    </>
  );
}
