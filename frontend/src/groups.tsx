/** 分组与频道管理。
 *
 * 版式基准：`docs/design/reference/img/p02-groups.png`（列表）、
 * `m01-group-edit.png` 与 `m02-channel-edit.png`（弹窗）。
 *
 * 频道上的 `tvg_id` / `tvg_name` / `logo` 和 `resolver_*` 都存在配置的
 * 未知字段里（`Channel.extra`），后端已经消费它们，所以这里直接读写同名键。
 */

import { type DragEvent, useCallback, useEffect, useMemo, useRef, useState } from 'react';

import {
  type QualityEffective,
  type QualityOverrideLike,
  type QualityResult,
  api,
  copyText,
  runQuality,
} from './api';
import { channelQualityDisplay, exemptLayerLabel } from './quality-display-core.js';
import { deselectGroupChannels, selectGroupChannels } from './group-selection.js';
import { headersToText, parseHeaders } from './headers';
import { Icon } from './icons';
import { channelModeOptions, modeCode, modeOptions, modeTip } from './modes';
import { QualityBadges } from './quality';
import { BypassCacheOption, manualRunMessage } from './quality-manual';
import { qualityModeOf, qualityWithEnabled, type QualityMode } from './quality-override';
import { ScriptManagerModal } from './scripts';
import { ChannelPreviewModal } from './player/ChannelPreviewModal';
import { PreviewButton, type PreviewRequest } from './player/PreviewButton';
import { SortViewDialog } from './sort-view';
import { SubscriptionOutputDialog } from './subscription-output';
import { sameNameBadge } from './sameNameCore.js';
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
  PageHead,
  QualityChoice,
  Select,
  Switch,
  useToast,
} from './ui';

export type Channel = {
  id: string;
  name: string;
  url: string;
  /** 频道级工作模式；缺省继承分组。 */
  mode?: string;
  /** `sync:auto`、`sync:<模式>` 或 `manual`。 */
  mode_source?: string;
  /** 来源订阅源 id；空表示本地频道。 */
  source_id?: string;
  source_key?: string;
  /** 跟随来源字段。缺失按 true 处理。 */
  sync_follow?: boolean;
  /** 上游原名。排序视图按当前显示名匹配，不直接使用它。 */
  source_name?: string;
  /** 本地回看（`常驻` 徽章的来源）。 */
  livestream?: boolean;
  /** 手工频道失败隐藏；缺省继承分组。只控制订阅隐藏，不影响检测。 */
  offline_on_fail?: boolean;
  /** 质量检测覆盖。`enabled` 为 `false` 时免检。 */
  quality?: QualityOverrideLike | null;
  /** DASH 轨道选择；空数组 = 全轨道（`全轨道` 徽章的来源）。 */
  selected_tracks?: string[];
  [key: string]: unknown;
};

export type SortViewItem = {
  key: string;
  name: string;
  /** `top`（默认）或 `bottom`。 */
  zone?: string;
};

export type SortView = {
  items?: SortViewItem[];
};

export type Group = {
  id: string;
  name: string;
  mode: string;
  access: string;
  format: string;
  /** `manual` 或 `sync`。 */
  origin?: string;
  source_id?: string;
  source_group?: string;
  /** 分组级「手工频道失败隐藏」。频道可单独覆盖。只控制订阅隐藏。 */
  offline_on_fail?: boolean;
  /** 质量检测覆盖。`enabled` 为 `false` 时免检。 */
  quality?: QualityOverrideLike | null;
  channels?: Channel[];
  /** 排序视图。只保存名称项与区，不改变基础频道顺序。 */
  sort_view?: SortView | null;
  /** 引用这个分组作为目标的全局频道匹配规则数。 */
  match_rule_refs?: number;
  [key: string]: unknown;
};

/** 检测状态里的健康探测条目。 */
export type HealthEntry = {
  checked_at: number;
  consecutive_fails: number;
  error: string | null;
  http_status: number | null;
  latency_ms: number | null;
  ok: boolean;
};

/** 行内检测状态：与前端提示优先级一致，服务端已计算。 */
export type ChannelProbe = {
  state: 'ok' | 'error' | 'exempt' | 'none';
  source: 'exempt' | 'quality' | 'health' | 'none';
  exempt_layer: string | null;
  offline: boolean;
  quality: QualityResult | null;
  health: HealthEntry | null;
};

/** `GET /api/panel/channels` 的频道项。只含列表显示与操作需要的字段。 */
export type ChannelItem = {
  gid: string;
  id: string;
  cid?: string;
  name: string;
  source_name?: string;
  url: string;
  play_url: string;
  source_id?: string;
  sync_follow?: boolean;
  livestream?: boolean;
  effective_mode: string;
  mode_differs: boolean;
  all_tracks: boolean;
  has_tvg_id: boolean;
  has_logo: boolean;
  prefetch?: unknown;
  view_role?: 'top' | 'bottom' | null;
  probe: ChannelProbe;
};

/** 分组头汇总。频道数组由 `/api/panel/channels` 按需加载。 */
export type GroupSummary = {
  id: string;
  name: string;
  mode: string;
  access: string;
  format: string;
  headers?: unknown;
  proxy?: unknown;
  prefetch?: unknown;
  offline_on_fail?: boolean;
  quality?: QualityOverrideLike | null;
  origin?: string;
  source_id?: string;
  source_group?: string;
  sort_view?: SortView | null;
  /** 引用这个分组作为目标的全局频道匹配规则数。 */
  match_rule_refs?: number;
  channel_total: number;
  quality_summary: {
    tested: number;
    valid: number;
    exempt: number;
    exempt_layers: Record<string, number>;
  };
  view_summary: {
    has_view: boolean;
    item_count: number;
    matched_channels: number;
    remainder_channels: number;
    total_channels: number;
    unmatched_items: number;
  };
  same_name_summary?: {
    configured: boolean;
    order: string;
    limit: number;
    override_count: number;
    matched_overrides: number;
    unmatched_overrides: number;
  };
  mode_summary: {
    explicit: number;
  };
  [key: string]: unknown;
};

export type GroupsMeta = {
  quality_enabled: boolean;
  health_enabled: boolean;
  last_quality_run_id: string;
  revision: number;
  play_token: string;
  sources: { id: string; name: string; enabled: boolean }[];
};

export type GroupsResponse = {
  meta: GroupsMeta;
  items: GroupSummary[];
};

export type ChannelsPage = {
  items: ChannelItem[];
  total: number;
  offset: number;
  limit: number;
  has_more: boolean;
  facets: {
    groups: { id: string; matched: number }[];
    total_groups: number;
  };
};

/** 每组每页 200 条频道。 */
const CHANNEL_PAGE_SIZE = 200;
/** 全选分组频道时使用的单页上限，与服务端 MAX_LIMIT 一致。 */
const SELECT_ALL_PAGE_SIZE = 500;
/** 批量改模式里「不改这一类」的选项值；空串另有含义（频道跟随分组）。 */
const BATCH_NONE = '__none__';
/** 展开加载的并发上限。 */
const CHANNEL_LOAD_CONCURRENCY = 4;

type GroupChannelState = {
  items: ChannelItem[];
  total: number;
  /** 首次加载已完成（可能还有下一页）。 */
  ready: boolean;
  loading: boolean;
  loadingMore: boolean;
  error: string;
};

type QueryResultState = {
  key: string;
  items: ChannelItem[];
  total: number;
  hasMore: boolean;
  loading: boolean;
  loadingMore: boolean;
  error: string;
  /** 错误来自“加载更多”；重试时继续追加，不重载第一页。 */
  errorFromMore: boolean;
  facets: { groups: { id: string; matched: number }[]; total_groups: number };
};

type OrderAction = 'top' | 'up' | 'down' | 'before' | 'after';

type ChannelQuery = {
  gid?: string;
  q?: string;
  probe?: string;
  source_id?: string;
  access?: string;
  order?: 'base';
  offset?: number;
  limit?: number;
};

function channelQueryString(params: ChannelQuery): string {
  const search = new URLSearchParams();
  if (params.gid) search.set('gid', params.gid);
  if (params.q) search.set('q', params.q);
  if (params.probe) search.set('probe', params.probe);
  if (params.source_id) search.set('source_id', params.source_id);
  if (params.access) search.set('access', params.access);
  if (params.order) search.set('order', params.order);
  if (params.offset !== undefined) search.set('offset', String(params.offset));
  if (params.limit !== undefined) search.set('limit', String(params.limit));
  const query = search.toString();
  return query === '' ? '' : `?${query}`;
}

function fetchChannelPage(params: ChannelQuery): Promise<ChannelsPage> {
  return api<ChannelsPage>('GET', `/channels${channelQueryString(params)}`);
}

/** 分页读取一个分组的全部频道 id。 */
async function fetchAllGroupChannelIds(gid: string): Promise<string[]> {
  const ids = new Set<string>();
  let offset = 0;
  for (;;) {
    const page = await fetchChannelPage({
      gid,
      order: 'base',
      offset,
      limit: SELECT_ALL_PAGE_SIZE,
    });
    for (const item of page.items) ids.add(item.id);
    offset += page.items.length;
    if (page.items.length === 0 || offset >= page.total) break;
  }
  return Array.from(ids);
}

/** 分组头的「全选本组频道」复选框。 */
function GroupChannelSelectAll({
  name,
  total,
  selectedCount,
  busy,
  disabled,
  onChange,
}: {
  name: string;
  total: number;
  selectedCount: number;
  busy: boolean;
  disabled: boolean;
  onChange: () => void;
}) {
  const ref = useRef<HTMLInputElement>(null);
  const allSelected = total > 0 && selectedCount >= total;
  const partial = selectedCount > 0 && !allSelected;
  useEffect(() => {
    if (ref.current) ref.current.indeterminate = partial;
  }, [partial]);
  const title =
    total <= 0
      ? '本组没有频道'
      : busy
        ? '正在读取本组频道…'
        : allSelected
          ? `取消选择本组全部 ${total} 个频道`
          : partial
            ? `已选 ${Math.min(selectedCount, total)} / ${total} 个频道；点击全选本组频道`
            : `选择本组全部 ${total} 个频道`;
  return (
    <label className="group-select-all" title={title}>
      <input
        ref={ref}
        type="checkbox"
        aria-label={`全选分组 ${name} 的频道`}
        checked={allSelected}
        disabled={disabled || total <= 0}
        onChange={onChange}
      />
      <span>{busy ? '选择中…' : '全选本组频道'}</span>
    </label>
  );
}


const ACCESS: { value: string; label: string; desc: string }[] = [
  { value: 'public', label: '公开', desc: '正常出现在订阅里。' },
  { value: 'archived', label: '归档', desc: '停播：不出现在订阅里，也不能播放。' },
];

const FORMATS: { value: string; label: string; desc: string }[] = [
  { value: 'hls', label: 'HLS', desc: '下发 m3u8 清单。' },
  { value: 'mpd', label: 'DASH', desc: '下发 mpd 清单。' },
];

/** 频道跟随源的规则说明。徽章与编辑表单共用。 */
const FOLLOW_HINT =
  '每次同步会用来源里的名称、地址和台标覆盖这个频道。手动改过这些字段后，频道停止跟随，之后的同步不再覆盖。';
const FIXED_HINT = '已停止跟随。同步不改名称、地址和台标。来源删除这个频道时，也会保留。';

/** 分组标题栏里的控件。点击这些控件不切换折叠。
 *
 * `.ops` 整块算控件：按钮密集，点偏到间隙不应折叠分组。
 */
const GROUP_HEAD_CONTROLS = 'button, input, select, textarea, a, .grip, .hover-tip, .ops';

/** 频道行里的操作控件。点击这些控件不切换选中。 */
const CHANNEL_ROW_CONTROLS = 'button, input, select, textarea, a, .grip';

/** 事件起点或终点落在控件上时返回 true。 */
function hitsControl(node: EventTarget | null): boolean {
  return node instanceof Element && node.closest(GROUP_HEAD_CONTROLS) !== null;
}

function hitsChannelControl(node: EventTarget | null): boolean {
  return node instanceof Element && node.closest(CHANNEL_ROW_CONTROLS) !== null;
}

/** 本页记住的已展开分组。只影响显示，不写回配置。 */
const GROUP_EXPANDED_KEY = 'tv_buddy_groups_expanded';

function readExpandedGroups(): string[] {
  try {
    const raw = localStorage.getItem(GROUP_EXPANDED_KEY);
    if (raw === null) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return Array.from(
      new Set(parsed.filter((item): item is string => typeof item === 'string')),
    );
  } catch {
    return [];
  }
}

/** 拖动落点：目标元素与插入方位。`after` 为真表示插到目标后面。 */
type DropMark = { el: HTMLElement; after: boolean };

/** 直接切换落点样式，避免拖动经过每一行都触发 React 重渲染。 */
function markDrop(ref: { current: DropMark | null }, el: HTMLElement | null, after = false) {
  const prev = ref.current;
  if (prev?.el === el && prev.after === after) return;
  if (prev) prev.el.classList.remove('drop-before', 'drop-after');
  ref.current = el ? { el, after } : null;
  if (el) el.classList.add(after ? 'drop-after' : 'drop-before');
}

/** 光标在元素竖向中线之后时返回 true，用于决定插到目标前还是后。 */
function afterMidpoint(event: DragEvent<HTMLElement>): boolean {
  const rect = event.currentTarget.getBoundingClientRect();
  return event.clientY > rect.top + rect.height / 2;
}

/**
 * 拖动影像：一条紧凑的标题条，光标落在影像中间。
 *
 * 默认影像只有把手，且锚在光标左上角，看不出在拖哪一项。
 * 影像由浏览器截取，追加后下一轮事件循环即可移除。
 */
function dragGhost(event: DragEvent<HTMLElement>, name: string, note: string) {
  const ghost = document.createElement('div');
  ghost.className = 'drag-ghost';
  const title = document.createElement('span');
  title.className = 'drag-ghost-name';
  title.textContent = name;
  ghost.append(title);
  const tag = document.createElement('span');
  tag.className = 'drag-ghost-note';
  tag.textContent = note;
  ghost.append(tag);
  document.body.append(ghost);
  const rect = ghost.getBoundingClientRect();
  event.dataTransfer.setDragImage(ghost, rect.width / 2, rect.height / 2);
  window.setTimeout(() => ghost.remove(), 0);
}

/** 读频道配置里的字符串字段；空串按未设置处理。 */
function text(channel: Channel, key: string): string {
  const value = channel[key];
  return typeof value === 'string' ? value : '';
}

type ProxyForm = { kind: string; addr: string; user: string; pass: string };
type GroupForm = {
  id: string;
  name: string;
  mode: string;
  access: string;
  format: string;
  headers: string;
  proxy: ProxyForm;
  offlineOnFail: boolean;
  /** 质量三态；`''` = 继承。 */
  qualityMode: QualityMode;
  /** 保留阈值与未知键；保存时只改 `enabled`。 */
  quality: QualityOverrideLike | null;
};
type ChannelForm = {
  id: string;
  name: string;
  url: string;
  logo: string;
  tvgId: string;
  tvgName: string;
  /** `''` = 跟随分组；其余是显式模式。 */
  mode: string;
  /** 打开弹窗时的模式。用来判断用户是否显式修改。 */
  originalMode: string;
  /** 当前值来自订阅源默认。 */
  modeFromSource: boolean;
  /** `static` = 直接用 URL；`script` = 交给解析脚本。 */
  upstream: 'static' | 'script';
  script: string;
  scriptArg: string;
  scriptTtl: string;
  livestream: boolean;
  timeshiftHours: string;
  timeshiftMaxGb: string;
  /** `''` = 跟随分组；`on` / `off` = 显式覆盖。 */
  offlineOnFail: '' | 'on' | 'off';
  /** 质量三态；`''` = 继承。 */
  qualityMode: QualityMode;
  /** 打开弹窗时的质量三态。用来显示未保存草稿。 */
  originalQualityMode: QualityMode;
  /** 保留阈值与未知键；保存时只改 `enabled`。 */
  quality: QualityOverrideLike | null;
  headers: string;
  proxy: ProxyForm;
  /** 来源源 id；空表示本地频道。 */
  sourceId: string;
  syncFollow: boolean;
  /** 打开弹窗时的跟随状态。用来判断用户是否显式切换。 */
  originalFollow: boolean;
};

/**
 * 预取覆盖的三态（`PrefetchOverrideCfg` 全是 `Option`）。
 *
 * - `''` 跟随全局：整个覆盖清空；
 * - `'inherit'` 只覆盖数量/并发，开关仍取全局值；
 * - `'on'` / `'off'` 显式开或关。
 */
type PrefetchForm = {
  state: '' | 'inherit' | 'on' | 'off';
  limit: string;
  concurrency: string;
};

const PREFETCH_OPTIONS: { value: PrefetchForm['state']; label: string; desc: string }[] = [
  { value: '', label: '跟随全局', desc: '使用上一级的预取设置。' },
  { value: 'inherit', label: '只覆盖数量与并发', desc: '开关仍跟随上一级。' },
  { value: 'on', label: '开启预取', desc: '为这个分组开启预取。' },
  { value: 'off', label: '关闭预取', desc: '为这个分组关闭预取。' },
];

function offlineOptions(
  qualityEnabled: boolean | null,
  detect: boolean | null,
): { value: ChannelForm['offlineOnFail']; label: string; desc: string }[] {
  const suffix = detect === true ? '（仍检测）' : '';
  const detection =
    detect === false
      ? '保存后本频道不参与质量检测。'
      : qualityEnabled === false
        ? '全局质量检测关闭时暂不探测。'
        : qualityEnabled === null
          ? '全局状态未知，是否探测以实际生效为准。'
          : detect === true
            ? '仍参与质量检测。'
            : '是否探测以实际生效状态为准。';
  return [
    { value: '', label: '跟随分组', desc: '使用分组里的手工频道失败处理。' },
    { value: 'off', label: `保留${suffix}`, desc: `质量失败时只记录，不从订阅隐藏。${detection}` },
    { value: 'on', label: `隐藏${suffix}`, desc: `质量失败时只从订阅隐藏，不删除频道。${detection}` },
  ];
}

type ProbeStatus = {
  tone: 'ok' | 'err' | 'muted';
  dot: '' | 'ok' | 'err';
  tip: string;
};

/// 频道行只显示一个圆点，颜色与说明来自服务端 probe 状态。
function channelProbeStatus(
  probe: ChannelProbe,
  qualityEnabled: boolean | null,
  healthEnabled: boolean,
): ProbeStatus {
  const exemptLayer = probe.exempt_layer ?? '';
  if (probe.source === 'exempt' || probe.state === 'exempt') {
    return {
      tone: 'muted',
      dot: '',
      tip: `免检频道不参与质量检测（来源：${exemptLayerLabel(exemptLayer)}）。`,
    };
  }
  const fromQuality = (item: QualityResult | undefined): ProbeStatus => {
    const hidden = item?.hidden === true || item?.action === 'hidden';
    const text = hidden ? '已隐藏' : item?.ok ? '正常' : '异常';
    const tone = hidden || !item?.ok ? 'err' : 'ok';
    return { tone, dot: tone, tip: `质量检测：${text}。` };
  };
  const fromHealth = (item: HealthEntry | undefined): ProbeStatus => {
    if (!item) {
      return { tone: 'muted', dot: '', tip: '健康探测还没有结果。' };
    }
    if (probe.offline) {
      return {
        tone: 'err',
        dot: 'err',
        tip: '健康探测失败，已从订阅清单移除。',
      };
    }
    if (item.ok) {
      const latency = item.latency_ms ? ` · ${item.latency_ms}ms` : '';
      return { tone: 'ok', dot: 'ok', tip: `健康探测成功${latency}。` };
    }
    const error = item.error ? `：${item.error}` : '';
    return { tone: 'err', dot: 'err', tip: `健康探测失败${error}。` };
  };
  if (probe.source === 'quality') {
    if (probe.state === 'none') {
      return { tone: 'muted', dot: '', tip: '质量检测已开启；还没有本频道结果。' };
    }
    return fromQuality(probe.quality ?? undefined);
  }
  if (probe.source === 'health') {
    return fromHealth(probe.health ?? undefined);
  }
  if (qualityEnabled === false) {
    return {
      tone: 'muted',
      dot: '',
      tip: healthEnabled ? '全局质量检测已关闭。' : '全局质量检测与健康探测均已关闭。',
    };
  }
  return {
    tone: 'muted',
    dot: '',
    tip: healthEnabled ? '健康探测还没有结果。' : '健康探测已关闭。',
  };
}

function emptyProxy(): ProxyForm {
  return { kind: 'http', addr: '', user: '', pass: '' };
}

function emptyPrefetch(): PrefetchForm {
  return { state: '', limit: '', concurrency: '' };
}

function proxyForm(raw: unknown): ProxyForm {
  if (!raw || typeof raw !== 'object') return emptyProxy();
  const value = raw as { kind?: string; addr?: string; username?: string; password?: string };
  return {
    kind: value.kind || 'http',
    addr: value.addr ?? '',
    user: value.username ?? '',
    pass: value.password ?? '',
  };
}

/** 表单 → `proxy` 字段；地址为空表示清空。 */
function proxyPayload(form: ProxyForm): Record<string, unknown> | null {
  if (form.addr.trim() === '') return null;
  return {
    kind: form.kind || 'http',
    addr: form.addr.trim(),
    username: form.user.trim() === '' ? undefined : form.user,
    password: form.pass.trim() === '' ? undefined : form.pass,
  };
}

/** 表单 → 后端 `prefetch` 字段；`null` 表示清空覆盖。 */
function prefetchPayload(form: PrefetchForm): Record<string, unknown> | null {
  if (form.state === '') return null;
  const payload: Record<string, unknown> = {};
  if (form.state !== 'inherit') payload.enabled = form.state === 'on';
  const limit = form.limit.trim();
  if (limit !== '') payload.prefetch_limit = Number(limit);
  const concurrency = form.concurrency.trim();
  if (concurrency !== '') payload.concurrency = Number(concurrency);
  return payload;
}

/** 后端 `prefetch` 字段 → 表单。 */
function prefetchForm(raw: unknown): PrefetchForm {
  if (!raw || typeof raw !== 'object') return emptyPrefetch();
  const value = raw as { enabled?: boolean; prefetch_limit?: number; concurrency?: number };
  const state: PrefetchForm['state'] =
    value.enabled === true ? 'on' : value.enabled === false ? 'off' : 'inherit';
  return {
    state,
    limit: value.prefetch_limit === undefined ? '' : String(value.prefetch_limit),
    concurrency: value.concurrency === undefined ? '' : String(value.concurrency),
  };
}

/** 列表里的预取标记；没有覆盖时不显示。 */
function PrefetchBadge({ raw }: { raw: unknown }) {
  if (!raw || typeof raw !== 'object') return null;
  const form = prefetchForm(raw);
  const label =
    form.state === 'off'
      ? '预取关闭'
      : form.state === 'on'
        ? '预取开启'
        : `预取 ${form.limit || '—'} 片 / ${form.concurrency || '—'} 并发`;
  return <Badge tone={form.state === 'off' ? 'warn' : 'muted'}>{label}</Badge>;
}

/** 网络配置区：代理 + 请求头 + 预取覆盖。三处共用。 */
function NetworkBlock({
  proxy,
  onProxy,
  headers,
  onHeaders,
  prefetch,
  onPrefetch,
  summary,
}: {
  proxy: ProxyForm;
  onProxy: (next: ProxyForm) => void;
  headers: string;
  onHeaders: (next: string) => void;
  prefetch: PrefetchForm;
  onPrefetch: (next: PrefetchForm) => void;
  summary: string;
}) {
  const numeric = prefetch.state !== '';
  return (
    <details className="block">
      <summary>
        <Icon name="settings" size={13} />
        {summary}
      </summary>
      <div className="fields">
        <Field label="代理类型" tip="读取频道时使用的代理协议。代理地址留空时不启用代理。">
          <Select
            ariaLabel="代理类型"
            value={proxy.kind}
            options={[
              { value: 'http', label: 'HTTP', desc: '普通 HTTP 代理。' },
              { value: 'https', label: 'HTTPS', desc: '加密的 HTTP 代理。' },
              { value: 'socks5', label: 'SOCKS5', desc: 'SOCKS5 代理。' },
            ]}
            onChange={(next) => onProxy({ ...proxy, kind: next })}
            compact
          />
        </Field>
        <Field label="代理地址" tip="读取频道时经过的代理。留空表示直接连接。">
          <input
            placeholder="127.0.0.1:8080，留空表示不用"
            value={proxy.addr}
            onChange={(e) => onProxy({ ...proxy, addr: e.target.value })}
          />
        </Field>
        <Field label="代理用户名" tip="代理需要认证时使用。">
          <input
            value={proxy.user}
            autoComplete="off"
            onChange={(e) => onProxy({ ...proxy, user: e.target.value })}
          />
        </Field>
        <Field label="代理密码" tip="代理需要认证时使用。密码只保存在本地数据库。">
          <input
            type="password"
            autoComplete="new-password"
            value={proxy.pass}
            onChange={(e) => onProxy({ ...proxy, pass: e.target.value })}
          />
        </Field>
      </div>
      <Field
        label="请求头"
        tip="读取频道时附加的请求头。源需要额外的身份信息时填写。"
        hint="每行一条，格式为「名称: 值」。留空表示不加。"
      >
        <textarea
          rows={3}
          placeholder="User-Agent: VLC/3.0"
          value={headers}
          onChange={(e) => onHeaders(e.target.value)}
        />
      </Field>
      <Field
        label="预取覆盖"
        tip="覆盖上一级的分组或全局预取设置。留空表示跟随上一级。"
        hint="数值留空表示不覆盖。"
      >
        <Select
          ariaLabel="预取覆盖"
          value={prefetch.state}
          options={PREFETCH_OPTIONS}
          onChange={(next) =>
            onPrefetch({ ...prefetch, state: next as PrefetchForm['state'] })
          }
          width={190}
        />
      </Field>
      {numeric && (
        <div className="fields">
          <Field label="单次上限（0 = 不限）" tip="每个清单最多预取的切片数。0 表示抓满清单窗口。">
            <NumberBox
              min={0}
              value={prefetch.limit}
              placeholder="留空不覆盖"
              onChange={(next) => onPrefetch({ ...prefetch, limit: next })}
            />
          </Field>
          <Field label="并发数（1-32）" tip="同时发出的预取请求数。过高会挤占带宽。">
            <NumberBox
              min={1}
              max={32}
              value={prefetch.concurrency}
              placeholder="留空不覆盖"
              onChange={(next) => onPrefetch({ ...prefetch, concurrency: next })}
            />
          </Field>
        </div>
      )}
    </details>
  );
}

export function GroupsPage({
  onDirtyChange,
}: {
  onDirtyChange?: (dirty: boolean) => void;
} = {}) {
  const { node, ok, err } = useToast();
  /** 分组头列表。频道数组另行按需加载，不放进这里。 */
  const [groups, setGroups] = useState<GroupSummary[]>([]);
  const [meta, setMeta] = useState<GroupsMeta | null>(null);
  /** 首次加载。已有数据后的刷新沿用列表，不切回加载占位。 */
  const [loading, setLoading] = useState(true);
  /** 页头刷新按钮的忙态。 */
  const [refreshing, setRefreshing] = useState(false);
  /** 频道关键字：匹配频道 ID、名称与源地址。 */
  const [keyword, setKeyword] = useState('');
  /** 防抖后的关键字，服务端查询使用。 */
  const [settledKeyword, setSettledKeyword] = useState('');
  /** 质量状态筛选桶：`ok`、`error`、`exempt`、`none`；空串表示全部。 */
  const [stateFilter, setStateFilter] = useState('');
  /** 来源筛选：源 id；空串表示全部。 */
  const [sourceFilter, setSourceFilter] = useState('');
  /** 分组筛选：分组 id；空串表示全部分组。 */
  const [groupFilter, setGroupFilter] = useState('');
  /** 访问范围筛选：`public`、`archived`；空串表示全部。 */
  const [accessFilter, setAccessFilter] = useState('');
  const [groupForm, setGroupForm] = useState<{
    form: GroupForm;
    prefetch: PrefetchForm;
    isNew: boolean;
  } | null>(null);
  const [channelForm, setChannelForm] = useState<{
    gid: string;
    form: ChannelForm;
    prefetch: PrefetchForm;
    isNew: boolean;
  } | null>(null);
  const [sortViewGroup, setSortViewGroup] = useState<Group | null>(null);
  const [outputGroup, setOutputGroup] = useState<GroupSummary | null>(null);
  /** 正在读取排序视图所需完整频道时的分组 id。 */
  const [loadingSortView, setLoadingSortView] = useState('');
  /** 正在读取频道详情时的 `gid/cid`。 */
  const [openingChannel, setOpeningChannel] = useState('');
  const [confirmBatch, setConfirmBatch] = useState(false);
  /** 批量改模式弹窗草稿。 */
  const [batchMode, setBatchMode] = useState<{ group: string; channel: string } | null>(null);
  const [batchBusy, setBatchBusy] = useState(false);
  const [removing, setRemoving] = useState<
    {
      kind: 'group' | 'channel';
      gid: string;
      cid?: string;
      label: string;
      synced?: boolean;
      refs?: number;
    } | null
  >(null);
  const [importing, setImporting] = useState<{ kind: 'json' | 'm3u'; force: boolean } | null>(null);
  const [importText, setImportText] = useState('');
  const [m3uMode, setM3uMode] = useState<'append' | 'merge' | 'replace'>('append');
  /** 正在发起单频道质量校验的 `gid/cid`。 */
  const [checkingQuality, setCheckingQuality] = useState('');
  /** 正在读取最新质量开关以打开校验确认框的 `gid/cid`。 */
  const [preparingQuality, setPreparingQuality] = useState('');
  const [qualityIgnoreCache, setQualityIgnoreCache] = useState(true);
  const [qualityConfirm, setQualityConfirm] = useState<{
    gid: string;
    cid: string;
    label: string;
    /** 手工频道不会移出分组。 */
    manual: boolean;
    /** 固定来源的同步频道失败后保留在分组。 */
    fixed: boolean;
    /** 打开确认框时的全局质量开关；`null` = 未知。 */
    measureOnly: boolean | null;
  } | null>(null);
  /** 弹窗里的生效设置。 */
  const [effective, setEffective] = useState<{
    key: string;
    loading: boolean;
    error: boolean;
    data: QualityEffective | null;
  } | null>(null);
  const [tracks, setTracks] = useState<{ gid: string; cid: string; body: string } | null>(null);
  /** 正在预览的频道。空表示未打开预览弹窗。 */
  const [previewRequest, setPreviewRequest] = useState<PreviewRequest | null>(null);
  /** 多选：批量删除与批量导出。 */
  const [multi, setMulti] = useState(false);
  const [selected, setSelected] = useState<string[]>([]);
  /** 选中的频道。分组单独记录，删除时再合并。 */
  const [selectedChannels, setSelectedChannels] = useState<{ gid: string; cid: string }[]>([]);
  /** 正在读取全组频道并全选的分组 id。空串表示没有读取。 */
  const [selectingAllGroup, setSelectingAllGroup] = useState('');
  const selectAllSeqRef = useRef(0);
  const selectingAllRef = useRef(false);
  const selectedCountByGroup = useMemo(() => {
    const counts = new Map<string, number>();
    for (const item of selectedChannels) {
      counts.set(item.gid, (counts.get(item.gid) ?? 0) + 1);
    }
    return counts;
  }, [selectedChannels]);
  /** 已展开的分组 id。默认空数组＝全部分组收起，不写回配置。 */
  const [expanded, setExpanded] = useState<string[]>(readExpandedGroups);
  /** 查询期间临时收起的分组。不持久化。 */
  const [searchCollapsed, setSearchCollapsed] = useState<string[]>([]);
  /** 浏览模式每组的频道缓存。 */
  const [channelCache, setChannelCache] = useState<Record<string, GroupChannelState>>({});
  const cacheRef = useRef<Record<string, GroupChannelState>>({});
  const cacheEpochRef = useRef(0);
  const inFlightRef = useRef<Map<string, number>>(new Map());
  const fetchSeqRef = useRef(0);
  /** 服务端跨分组查询结果。 */
  const [query, setQuery] = useState<QueryResultState | null>(null);
  const [queryReload, setQueryReload] = useState(0);
  const querySeqRef = useRef(0);
  const baselineSeqRef = useRef(0);
  const metaRef = useRef<GroupsMeta | null>(null);
  const channelOpenSeqRef = useRef(0);
  const qualityConfirmSeqRef = useRef(0);
  /** 正在拖动的分组 id。为空表示没有拖动。 */
  const [dragging, setDragging] = useState('');
  /** 正在拖动的频道。只允许在同一分组内排序。 */
  const [draggingChannel, setDraggingChannel] = useState<{ gid: string; cid: string } | null>(
    null,
  );
  /** 拖动落点的 DOM 引用。直接用 class 画插入线，不走 state。 */
  const groupDropRef = useRef<DropMark | null>(null);
  const channelDropRef = useRef<DropMark | null>(null);
  /** 标题栏按下时的元素。按下与松开不在同一元素时，click 落在共同祖先上。 */
  const headPress = useRef<EventTarget | null>(null);
  /** 解析脚本列表；打开频道弹窗时按需加载。 */
  const [scripts, setScripts] = useState<string[]>([]);
  /** 解析脚本管理弹窗。从频道表单打开，不离开当前编辑。 */
  const [scriptManagerOpen, setScriptManagerOpen] = useState(false);

  /** 来源 id → 源名称。来自分组页自己的读接口。 */
  const sourceNames = useMemo(
    () =>
      Object.fromEntries(
        (meta?.sources ?? []).map((source) => [source.id, source.name || source.id]),
      ),
    [meta],
  );
  const qualityEnabled = meta ? meta.quality_enabled : null;
  const healthEnabled = meta?.health_enabled ?? false;
  const qualityLastRunId = meta?.last_quality_run_id ?? '';
  const keywordTrimmed = keyword.trim();
  const channelLevelFiltering =
    settledKeyword !== '' || stateFilter !== '' || sourceFilter !== '';
  const queryMode = channelLevelFiltering;
  const sortLockedByFilter =
    keywordTrimmed !== '' ||
    stateFilter !== '' ||
    sourceFilter !== '' ||
    groupFilter !== '' ||
    accessFilter !== '';
  const isExpanded = (gid: string) =>
    queryMode ? !searchCollapsed.includes(gid) : expanded.includes(gid);

  useEffect(() => {
    const next = keyword.trim();
    if (next === '') {
      setSettledKeyword('');
      return;
    }
    const timer = window.setTimeout(() => setSettledKeyword(next), 250);
    return () => window.clearTimeout(timer);
  }, [keyword]);

  // 筛选条件变化后，重新从默认展开状态开始。
  useEffect(() => {
    setSearchCollapsed([]);
  }, [settledKeyword, stateFilter, sourceFilter, groupFilter, accessFilter]);

  // 展开状态只影响本页显示，按浏览器记住。
  useEffect(() => {
    try {
      localStorage.setItem(GROUP_EXPANDED_KEY, JSON.stringify(expanded));
    } catch {
      // 隐私模式禁用存储。本次会话仍然生效。
    }
  }, [expanded]);

  // 分组被删除后，清掉失效的分组筛选。
  useEffect(() => {
    if (groupFilter !== '' && !groups.some((group) => group.id === groupFilter)) {
      setGroupFilter('');
    }
  }, [groups, groupFilter]);

  // 选中具体分组时展开它，保证筛选后能看到频道。
  useEffect(() => {
    if (groupFilter === '') return;
    setExpanded((current) =>
      current.includes(groupFilter) ? current : [...current, groupFilter],
    );
  }, [groupFilter]);

  const loadBaseline = useCallback(
    async (silent = false): Promise<boolean> => {
      const seq = ++baselineSeqRef.current;
      try {
        const body = await api<GroupsResponse>('GET', '/groups');
        if (seq !== baselineSeqRef.current) return false;
        setGroups(body.items);
        metaRef.current = body.meta;
        setMeta(body.meta);
        const live = new Set(body.items.map((group) => group.id));
        const keepLive = (current: string[]) => {
          const next = current.filter((id) => live.has(id));
          return next.length === current.length ? current : next;
        };
        setExpanded(keepLive);
        setSearchCollapsed(keepLive);
        for (const gid of Array.from(inFlightRef.current.keys())) {
          if (!live.has(gid)) inFlightRef.current.delete(gid);
        }
        const nextCache: Record<string, GroupChannelState> = {};
        for (const [gid, state] of Object.entries(cacheRef.current)) {
          if (live.has(gid)) nextCache[gid] = state;
        }
        cacheRef.current = nextCache;
        setChannelCache(nextCache);
        return true;
      } catch (error) {
        if (seq === baselineSeqRef.current && !silent) {
          err(error instanceof Error ? error.message : String(error));
        }
        return false;
      } finally {
        if (seq === baselineSeqRef.current) setLoading(false);
      }
    },
    [err],
  );

  useEffect(() => {
    void loadBaseline();
  }, [loadBaseline]);

  const putGroupCache = useCallback((gid: string, state: GroupChannelState) => {
    const next = { ...cacheRef.current, [gid]: state };
    cacheRef.current = next;
    setChannelCache(next);
  }, []);

  const deleteGroupCache = useCallback((gid: string) => {
    inFlightRef.current.delete(gid);
    if (!(gid in cacheRef.current)) return;
    const next = { ...cacheRef.current };
    delete next[gid];
    cacheRef.current = next;
    setChannelCache(next);
  }, []);

  const resetAllCaches = useCallback(() => {
    cacheEpochRef.current += 1;
    inFlightRef.current.clear();
    cacheRef.current = {};
    setChannelCache({});
  }, []);

  /** 已读完整组频道后，移除该组不再存在的选中项。 */
  const pruneSelectedChannels = useCallback((gid: string, items: { id: string }[]) => {
    const alive = new Set(items.map((item) => item.id));
    setSelectedChannels((current) => {
      const next = current.filter((item) => item.gid !== gid || alive.has(item.cid));
      return next.length === current.length ? current : next;
    });
  }, []);

  /** 加载一个分组的频道。首次加载或“加载更多”。 */
  const loadGroupChannels = useCallback(
    async (gid: string, opts?: { append?: boolean; force?: boolean }) => {
      const current = cacheRef.current[gid];
      if (opts?.append) {
        if (!current || !current.ready || current.loadingMore || current.loading) return;
        if (current.items.length >= current.total) return;
      } else if (!opts?.force) {
        if (current && (current.ready || current.loading || current.error !== '')) return;
      }
      const token = ++fetchSeqRef.current;
      const epoch = cacheEpochRef.current;
      inFlightRef.current.set(gid, token);
      const offset = opts?.append ? current?.items.length ?? 0 : 0;
      const baseState: GroupChannelState = opts?.append && current
        ? { ...current, loadingMore: true, error: '' }
        : {
            items: opts?.force ? current?.items ?? [] : [],
            total: current?.total ?? 0,
            ready: false,
            loading: true,
            loadingMore: false,
            error: '',
          };
      putGroupCache(gid, baseState);
      try {
        const page = await fetchChannelPage({
          gid,
          offset,
          limit: CHANNEL_PAGE_SIZE,
        });
        if (epoch !== cacheEpochRef.current || inFlightRef.current.get(gid) !== token) return;
        const latest = cacheRef.current[gid] ?? baseState;
        const items = opts?.append ? [...latest.items, ...page.items] : page.items;
        putGroupCache(gid, {
          items,
          total: page.total,
          ready: true,
          loading: false,
          loadingMore: false,
          error: '',
        });
        if (items.length >= page.total) pruneSelectedChannels(gid, items);
      } catch (error) {
        if (epoch !== cacheEpochRef.current || inFlightRef.current.get(gid) !== token) return;
        const latest = cacheRef.current[gid] ?? baseState;
        putGroupCache(gid, {
          ...latest,
          // “加载更多”失败保留 ready，重试按钮才能继续追加。
          ready: opts?.append ? latest.ready : false,
          loading: false,
          loadingMore: false,
          error: error instanceof Error ? error.message : String(error),
        });
      } finally {
        if (inFlightRef.current.get(gid) === token) inFlightRef.current.delete(gid);
      }
    },
    [putGroupCache, pruneSelectedChannels],
  );

  // 浏览模式：展开的分组按需加载第一页，并发受限。
  useEffect(() => {
    if (loading || queryMode) return;
    const visibleIds = groups
      .filter(
        (group) =>
          (groupFilter === '' || group.id === groupFilter) &&
          (accessFilter === '' || group.access === accessFilter),
      )
      .map((group) => group.id);
    const pending = visibleIds.filter((gid) => {
      if (!expanded.includes(gid) || inFlightRef.current.has(gid)) return false;
      const state = cacheRef.current[gid];
      return !state || (!state.ready && !state.loading && state.error === '');
    });
    let slots = CHANNEL_LOAD_CONCURRENCY - inFlightRef.current.size;
    for (const gid of pending) {
      if (slots <= 0) break;
      void loadGroupChannels(gid);
      slots -= 1;
    }
  }, [
    groups,
    expanded,
    groupFilter,
    accessFilter,
    queryMode,
    loading,
    channelCache,
    loadGroupChannels,
  ]);

  const queryFilterKey = JSON.stringify([
    settledKeyword,
    stateFilter,
    sourceFilter,
    groupFilter,
    accessFilter,
  ]);

  // 频道级筛选：一次服务端跨分组查询，不分组建循环请求。
  useEffect(() => {
    if (!queryMode) {
      querySeqRef.current += 1;
      setQuery(null);
      return;
    }
    const token = ++querySeqRef.current;
    let active = true;
    setQuery((previous) =>
      previous && previous.key === queryFilterKey
        ? { ...previous, loading: true, loadingMore: false, error: '', errorFromMore: false }
        : {
            key: queryFilterKey,
            items: [],
            total: 0,
            hasMore: false,
            loading: true,
            loadingMore: false,
            error: '',
            errorFromMore: false,
            facets: { groups: [], total_groups: 0 },
          },
    );
    void fetchChannelPage({
      q: settledKeyword,
      probe: stateFilter,
      source_id: sourceFilter,
      gid: groupFilter,
      access: accessFilter,
      offset: 0,
      limit: CHANNEL_PAGE_SIZE,
    })
      .then((page) => {
        if (!active || token !== querySeqRef.current) return;
        setQuery({
          key: queryFilterKey,
          items: page.items,
          total: page.total,
          hasMore: page.has_more,
          loading: false,
          loadingMore: false,
          error: '',
          errorFromMore: false,
          facets: page.facets,
        });
      })
      .catch((error) => {
        if (!active || token !== querySeqRef.current) return;
        const message = error instanceof Error ? error.message : String(error);
        setQuery((previous) => ({
          key: queryFilterKey,
          items: previous && previous.key === queryFilterKey ? previous.items : [],
          total: previous && previous.key === queryFilterKey ? previous.total : 0,
          hasMore: previous && previous.key === queryFilterKey ? previous.hasMore : false,
          loading: false,
          loadingMore: false,
          error: message,
          errorFromMore: false,
          facets:
            previous && previous.key === queryFilterKey
              ? previous.facets
              : { groups: [], total_groups: 0 },
        }));
      });
    return () => {
      active = false;
    };
  }, [
    queryMode,
    queryFilterKey,
    queryReload,
    settledKeyword,
    stateFilter,
    sourceFilter,
    groupFilter,
    accessFilter,
  ]);

  const loadMoreQuery = useCallback(async () => {
    const current = query;
    if (
      !current ||
      current.key !== queryFilterKey ||
      current.loading ||
      current.loadingMore ||
      !current.hasMore
    ) {
      return;
    }
    const key = queryFilterKey;
    const token = ++querySeqRef.current;
    setQuery({ ...current, loadingMore: true, error: '', errorFromMore: false });
    try {
      const page = await fetchChannelPage({
        q: settledKeyword,
        probe: stateFilter,
        source_id: sourceFilter,
        gid: groupFilter,
        access: accessFilter,
        offset: current.items.length,
        limit: CHANNEL_PAGE_SIZE,
      });
      if (token !== querySeqRef.current) return;
      setQuery((previous) => {
        if (!previous || previous.key !== key) return previous;
        return {
          ...previous,
          items: [...previous.items, ...page.items],
          total: page.total,
          hasMore: page.has_more,
          loadingMore: false,
          error: '',
          errorFromMore: false,
          facets: page.facets,
        };
      });
    } catch (error) {
      if (token !== querySeqRef.current) return;
      const message = error instanceof Error ? error.message : String(error);
      setQuery((previous) =>
        previous && previous.key === key
          ? { ...previous, loadingMore: false, error: message, errorFromMore: true }
          : previous,
      );
    }
  }, [
    query,
    queryFilterKey,
    settledKeyword,
    stateFilter,
    sourceFilter,
    groupFilter,
    accessFilter,
  ]);

  const reloadAll = useCallback(
    async (silent = false): Promise<boolean> => {
      const okBase = await loadBaseline(silent);
      if (!okBase) return false;
      resetAllCaches();
      setQueryReload((value) => value + 1);
      return true;
    },
    [loadBaseline, resetAllCaches],
  );

  const refreshGroup = useCallback(
    async (gid?: string) => {
      // loadBaseline 被并发刷新取代时仍要清理目标组并重读查询，
      // 否则该组会保留刷新前的频道缓存。
      await loadBaseline(true);
      if (gid) deleteGroupCache(gid);
      if (queryMode) setQueryReload((value) => value + 1);
    },
    [loadBaseline, deleteGroupCache, queryMode],
  );

  /** 页头刷新：保留筛选、展开与选择，只重读当前需要的数据。 */
  const refresh = async () => {
    setRefreshing(true);
    try {
      await reloadAll();
    } finally {
      setRefreshing(false);
    }
  };

  // 质量结果变化后，刷新分组汇总与当前加载中的频道状态。
  useEffect(() => {
    const onQualityChanged = () => {
      void reloadAll(true);
    };
    window.addEventListener('tv-buddy:quality-changed', onQualityChanged);
    return () => window.removeEventListener('tv-buddy:quality-changed', onQualityChanged);
  }, [reloadAll]);

  /** 分组弹窗的生效提示。来自分组汇总，不依赖加载全部频道。 */
  const groupEffectiveHint = (() => {
    if (!groupForm) return '';
    if (groupForm.isNew) {
      if (qualityEnabled === false) return '保存后：全局质量检测已关闭，组内频道不探测。';
      if (qualityEnabled === null) return '全局质量检测状态未知；保存后按实际状态计算。';
      return '';
    }
    const group = groups.find((item) => item.id === groupForm.form.id);
    if (group?.access === 'archived') return '';
    if (qualityEnabled === false) return '当前：全局质量检测已关闭，组内频道不探测。';
    if (qualityEnabled === null) {
      return '全局质量检测状态未知；下方仅显示本分组设置。';
    }
    if (!group) return '';
    const total = group.channel_total;
    if (total === 0) return '';
    const summary = group.quality_summary;
    if (summary.exempt === 0) return `当前：组内 0 / ${total} 个频道免检。`;
    const layers = Object.entries(summary.exempt_layers)
      .filter(([, count]) => count > 0)
      .map(([layer]) => layer);
    const source = layers.length === 1 ? `（来源：${exemptLayerLabel(layers[0])}）` : '';
    return summary.exempt === total
      ? `当前：组内 ${total} 个频道全部免检${source}。`
      : `当前：组内 ${summary.exempt} / ${total} 个频道免检${source}。`;
  })();

  /** 频道弹窗标题旁的生效状态。与列表徽章一致。 */
  const channelDisplay = channelForm
    ? channelQualityDisplay(
        channelForm.isNew,
        channelForm.form.qualityMode,
        effective?.key === `${channelForm.gid}/${channelForm.form.id}` ? effective : null,
        qualityEnabled,
        channelForm.form.originalQualityMode,
      )
    : null;
  /** 频道弹窗草稿的探测状态；`null` = 无法确定。 */
  const channelDetect =
    channelDisplay?.badge === '必检'
      ? true
      : channelDisplay?.badge === '免检' || channelDisplay?.badge === '已关闭'
        ? false
        : null;

  /** 打开确认框前重读分组页摘要，避免用加载时的旧开关描述后果。 */
  const openQualityConfirm = async (
    gid: string,
    cid: string,
    label: string,
    manual: boolean,
    fixed: boolean,
  ) => {
    const seq = ++qualityConfirmSeqRef.current;
    setPreparingQuality(`${gid}/${cid}`);
    try {
      const okBase = await loadBaseline(true);
      if (seq !== qualityConfirmSeqRef.current) return;
      setQualityIgnoreCache(true);
      const currentMeta = okBase ? metaRef.current : null;
      setQualityConfirm({
        gid,
        cid,
        label,
        manual,
        fixed,
        measureOnly: currentMeta ? !currentMeta.quality_enabled : null,
      });
    } finally {
      if (seq === qualityConfirmSeqRef.current) setPreparingQuality('');
    }
  };

  const checkQuality = async (gid: string, cid: string, ignoreCache: boolean) => {
    const key = `${gid}/${cid}`;
    setCheckingQuality(key);
    try {
      const result = await runQuality('channel', key, 'quick', ignoreCache);
      ok(manualRunMessage(result));
      window.dispatchEvent(new Event('tv-buddy:quality-changed'));
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setCheckingQuality('');
    }
  };

  // 分组被删除后，清掉失效的分组与频道选中项。
  useEffect(() => {
    const groupIds = new Set(groups.map((group) => group.id));
    setSelected((current) => {
      const next = current.filter((gid) => groupIds.has(gid));
      return next.length === current.length ? current : next;
    });
    setSelectedChannels((current) => {
      const next = current.filter((item) => groupIds.has(item.gid));
      return next.length === current.length ? current : next;
    });
  }, [groups]);

  /** 重新读取解析脚本。返回文件名，供脚本管理关闭后校正选中项。 */
  const loadScripts = useCallback(async () => {
    try {
      const body = await api<{ scripts?: { name: string }[] }>('GET', '/resolver/scripts');
      const names = (body.scripts ?? []).map((item) => item.name);
      setScripts(names);
      return names;
    } catch {
      // 没有脚本目录时保持空列表。
      return [] as string[];
    }
  }, []);

  const saveGroup = async () => {
    if (!groupForm) return;
    const { form, prefetch, isNew } = groupForm;
    const payload = {
      name: form.name,
      mode: form.mode,
      access: form.access,
      format: form.format,
      headers: parseHeaders(form.headers),
      proxy: proxyPayload(form.proxy),
      prefetch: prefetchPayload(prefetch),
      offline_on_fail: form.offlineOnFail,
      quality: qualityWithEnabled(form.quality, form.qualityMode),
    };
    try {
      if (isNew) {
        await api('POST', '/groups', { id: form.id, ...payload });
        setExpanded((current) =>
          current.includes(form.id) ? current : [...current, form.id],
        );
        setSearchCollapsed((current) => current.filter((id) => id !== form.id));
      } else {
        await api('PUT', `/groups/${form.id}`, payload);
      }
      setGroupForm(null);
      ok(isNew ? '分组已创建' : '分组已保存');
      await refreshGroup(isNew ? undefined : form.id);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** 关闭频道表单并作废在途详情请求。 */
  const closeChannelForm = () => {
    channelOpenSeqRef.current += 1;
    setOpeningChannel('');
    setChannelForm(null);
  };

  const saveChannel = async () => {
    if (!channelForm) return;
    const { gid, form, prefetch, isNew } = channelForm;
    // `Channel.extra` 不能存 null，清空字段一律写空串。
    const payload: Record<string, unknown> = {
      name: form.name,
      url: form.url,
      logo: form.logo.trim(),
      tvg_id: form.tvgId.trim(),
      tvg_name: form.tvgName.trim(),
      resolver_script: form.upstream === 'script' ? form.script.trim() : '',
      resolver_arg: form.upstream === 'script' ? form.scriptArg : '',
      resolver_ttl: form.upstream === 'script' ? Number(form.scriptTtl) || 30 : 30,
      livestream: form.livestream,
      timeshift_hours: form.livestream ? Number(form.timeshiftHours) || 0 : 0,
      timeshift_max_gb: form.livestream ? Number(form.timeshiftMaxGb) || 0 : 0,
      // `null` 清空覆盖，回到跟随分组。
      offline_on_fail: form.offlineOnFail === '' ? null : form.offlineOnFail === 'on',
      quality: qualityWithEnabled(form.quality, form.qualityMode),
      headers: parseHeaders(form.headers),
      proxy: proxyPayload(form.proxy),
      prefetch: prefetchPayload(prefetch),
    };
    if (form.mode !== form.originalMode) {
      payload.mode = form.mode === '' ? null : form.mode;
    }
    // 只在用户显式切换时发送；否则由服务端按来源字段变化自动固定。
    if (!isNew && form.syncFollow !== form.originalFollow) {
      payload.sync_follow = form.syncFollow;
    }
    try {
      if (isNew) {
        await api('POST', `/groups/${gid}/channels`, { id: form.id, ...payload });
        setExpanded((current) => (current.includes(gid) ? current : [...current, gid]));
        setSearchCollapsed((current) => current.filter((id) => id !== gid));
      } else {
        await api('PUT', `/groups/${gid}/channels/${form.id}`, payload);
      }
      closeChannelForm();
      ok(isNew ? '频道已创建' : '频道已保存');
      await refreshGroup(gid);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const doRemove = async () => {
    if (!removing) return;
    const { kind, gid, cid } = removing;
    try {
      if (kind === 'group') {
        await api('DELETE', `/groups/${gid}`);
        ok('分组已删除');
        setSelected((current) => current.filter((item) => item !== gid));
        setSelectedChannels((current) => current.filter((item) => item.gid !== gid));
        setExpanded((current) => current.filter((item) => item !== gid));
        setSearchCollapsed((current) => current.filter((item) => item !== gid));
        setRemoving(null);
        await refreshGroup(undefined);
      } else {
        await api('DELETE', `/groups/${gid}/channels/${cid}`);
        ok('频道已删除');
        setSelectedChannels((current) =>
          current.filter((item) => !(item.gid === gid && item.cid === cid)),
        );
        setRemoving(null);
        await refreshGroup(gid);
      }
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const detach = async (kind: 'group' | 'channel', gid: string, cid?: string) => {
    try {
      await api(
        'POST',
        kind === 'group'
          ? `/groups/${gid}/detach`
          : `/groups/${gid}/channels/${cid}/detach`,
      );
      ok(kind === 'group' ? '分组已断开订阅' : '频道已断开订阅');
      await refreshGroup(gid);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const copy = async (value: string, label: string) => {
    const done = await copyText(value);
    if (done) ok(`${label}已复制`);
    else err('复制失败，请手动选取');
  };

  /** 按 id 和动作在本地数组中算出新顺序。无变化时返回 null。 */
  const reorderLocal = <T extends { id: string }>(
    items: T[],
    id: string,
    action: OrderAction,
    anchor?: string,
  ): T[] | null => {
    const from = items.findIndex((item) => item.id === id);
    if (from < 0) return null;
    if (action === 'top') {
      if (from === 0) return null;
      const next = [...items];
      const [moved] = next.splice(from, 1);
      next.unshift(moved);
      return next;
    }
    if (action === 'up') {
      if (from === 0) return null;
      const next = [...items];
      [next[from - 1], next[from]] = [next[from], next[from - 1]];
      return next;
    }
    if (action === 'down') {
      if (from + 1 >= items.length) return null;
      const next = [...items];
      [next[from], next[from + 1]] = [next[from + 1], next[from]];
      return next;
    }
    if (!anchor) return null;
    const target = items.findIndex((item) => item.id === anchor);
    if (target < 0 || target === from) return null;
    const next = [...items];
    const [moved] = next.splice(from, 1);
    const targetIndex = next.findIndex((item) => item.id === anchor);
    if (targetIndex < 0) return null;
    const insertAt = targetIndex + (action === 'after' ? 1 : 0);
    if (insertAt === from) return null;
    next.splice(insertAt, 0, moved);
    return next;
  };

  /** 调整分组顺序：只调专用顺序接口，不再整份读写配置。 */
  const moveGroupOrder = async (gid: string, action: OrderAction, anchor?: string) => {
    const next = reorderLocal(groups, gid, action, anchor);
    if (!next) return;
    setGroups(next);
    try {
      await api('POST', `/groups/${gid}/order`, {
        action,
        ...(anchor ? { anchor } : {}),
      });
      ok('顺序已保存');
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
      await loadBaseline(true);
    }
  };

  /** 按 id 上移或下移分组。 */
  const moveGroup = (gid: string, delta: number) => {
    void moveGroupOrder(gid, delta < 0 ? 'up' : 'down');
  };

  /** 拖动或置顶排序：`targetGid` 为空表示把分组移到第一位。 */
  const moveGroupTo = (gid: string, targetGid: string | null, after = false) => {
    void moveGroupOrder(
      gid,
      targetGid === null ? 'top' : after ? 'after' : 'before',
      targetGid ?? undefined,
    );
  };

  /** 调整频道基础顺序：只提交动作与锚点，位置由服务端在完整列表中算。 */
  const moveChannelOrder = async (
    gid: string,
    cid: string,
    action: OrderAction,
    anchor?: string,
  ) => {
    const state = cacheRef.current[gid];
    if (!state) return;
    const from = state.items.findIndex((item) => item.id === cid);
    if (from < 0) return;
    const boundaryDown =
      action === 'down' &&
      from === state.items.length - 1 &&
      state.items.length < state.total;
    if (!boundaryDown) {
      const next = reorderLocal(state.items, cid, action, anchor);
      if (!next) return;
      putGroupCache(gid, { ...state, items: next });
    }
    try {
      await api('POST', `/groups/${gid}/channels/${cid}/order`, {
        action,
        ...(anchor ? { anchor } : {}),
      });
      ok('顺序已保存');
      if (boundaryDown) {
        // 目标在未加载页时重读第一页，保持与服务端完整顺序一致。
        putGroupCache(gid, state);
        await loadGroupChannels(gid, { force: true });
      }
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
      putGroupCache(gid, state);
      await refreshGroup(gid);
    }
  };

  /** 在缓存里按 id 上移或下移频道。 */
  const moveChannel = (gid: string, cid: string, delta: number) => {
    void moveChannelOrder(gid, cid, delta < 0 ? 'up' : 'down');
  };

  /** 把频道插到目标频道的前面或后面；`targetCid` 为空表示移到第一位。 */
  const moveChannelTo = (
    gid: string,
    cid: string,
    targetCid: string | null,
    after = false,
  ) => {
    void moveChannelOrder(
      gid,
      cid,
      targetCid === null ? 'top' : after ? 'after' : 'before',
      targetCid ?? undefined,
    );
  };

  const submitImport = async () => {
    if (!importing) return;
    const { kind, force } = importing;
    try {
      if (kind === 'm3u') {
        const result = await api<{
          parsed_channels: number;
          added_groups: number;
          merged_channels: number;
          replaced_groups: number;
          skipped_groups: number;
        }>('POST', '/groups/import/m3u', { text: importText, mode: m3uMode });
        ok(
          `已解析 ${result.parsed_channels} 个频道：新增 ${result.added_groups} 组、合并 ${result.merged_channels} 个频道、替换 ${result.replaced_groups} 组、跳过 ${result.skipped_groups} 组`,
        );
      } else {
        let parsed: unknown;
        try {
          parsed = JSON.parse(importText);
        } catch {
          err('JSON 解析失败，请检查格式');
          return;
        }
        if (!Array.isArray(parsed)) {
          err('JSON 必须是分组数组');
          return;
        }
        const result = await api<{ imported: number; skipped: number }>(
          'POST',
          force ? '/groups/import/force' : '/groups/import',
          parsed,
        );
        ok(
          force
            ? `已覆盖导入 ${result.imported} 个分组`
            : `已导入 ${result.imported} 个分组，跳过 ${result.skipped} 个同 ID`,
        );
      }
      setImporting(null);
      setImportText('');
      await reloadAll();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** 导出全部：把 `GET /groups/export` 的原文下载成 `groups.json`。 */
  const exportAll = async () => {
    await download('/groups/export', 'groups.json', '分组已导出');
  };

  /** 复制该分组的 M3U 订阅链接。链接里带当前账号的播放凭证。 */
  const copyGroupPlaylist = async (group: { id: string; name?: string }) => {
    const playToken = meta?.play_token ?? '';
    if (playToken === '') {
      err('播放凭证未就绪，请刷新页面后再试');
      return;
    }
    const link = `${location.origin}/api/sub/${encodeURIComponent(playToken)}/${encodeURIComponent(group.id)}/playlist.m3u`;
    await copy(link, `分组「${group.name || group.id}」的 M3U 链接`);
  };

  const download = async (path: string, filename: string, done: string) => {
    try {
      const data = await api<unknown>('GET', path);
      const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = filename;
      anchor.click();
      URL.revokeObjectURL(url);
      ok(done);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** DASH 轨道预览：`GET /dash/tracks/{gid}/{cid}`。 */
  const showTracks = async (gid: string, cid: string) => {
    try {
      const data = await api<{ tracks?: unknown[] }>('GET', `/dash/tracks/${gid}/${cid}`);
      setTracks({ gid, cid, body: JSON.stringify(data.tracks ?? data, null, 2) });
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const toggleSelected = (gid: string) => {
    setSelected((current) =>
      current.includes(gid) ? current.filter((item) => item !== gid) : [...current, gid],
    );
  };

  const toggleChannelSelected = (gid: string, cid: string) => {
    setSelectedChannels((current) =>
      current.some((item) => item.gid === gid && item.cid === cid)
        ? current.filter((item) => !(item.gid === gid && item.cid === cid))
        : [...current, { gid, cid }],
    );
  };

  const isChannelSelected = (gid: string, cid: string) =>
    selectedChannels.some((item) => item.gid === gid && item.cid === cid);

  /** 取消正在进行的「全选本组频道」读取。 */
  const cancelSelectAllChannels = () => {
    selectAllSeqRef.current += 1;
    selectingAllRef.current = false;
    setSelectingAllGroup('');
  };

  /** 全选或取消一个分组的全部频道。未加载的频道按需分页读取。 */
  const toggleGroupChannels = async (group: GroupSummary) => {
    const gid = group.id;
    const total = group.channel_total;
    if (total <= 0 || selectingAllRef.current) return;
    const selectedCount = selectedCountByGroup.get(gid) ?? 0;
    if (selectedCount >= total) {
      setSelectedChannels((current) => deselectGroupChannels(current, gid));
      return;
    }
    const token = ++selectAllSeqRef.current;
    selectingAllRef.current = true;
    setSelectingAllGroup(gid);
    try {
      const ids = await fetchAllGroupChannelIds(gid);
      if (token !== selectAllSeqRef.current) return;
      setSelectedChannels((current) => selectGroupChannels(current, gid, ids));
    } catch (error) {
      if (token !== selectAllSeqRef.current) return;
      err(
        `读取分组 ${group.name || gid} 的频道失败：${
          error instanceof Error ? error.message : String(error)
        }`,
      );
    } finally {
      if (token === selectAllSeqRef.current) {
        selectingAllRef.current = false;
        setSelectingAllGroup('');
      }
    }
  };

  /** 折叠或展开一个分组的频道列表。 */
  const toggleCollapsed = (gid: string) => {
    const toggle = (current: string[]) =>
      current.includes(gid) ? current.filter((item) => item !== gid) : [...current, gid];
    if (queryMode) setSearchCollapsed(toggle);
    else setExpanded(toggle);
  };

  /** 批量导出：逐个 `GET /groups/{gid}/export`，合成一个 JSON 数组。 */
  const exportSelected = async () => {
    try {
      const items = await Promise.all(
        selected.map((gid) => api<unknown>('GET', `/groups/${gid}/export`)),
      );
      const blob = new Blob([JSON.stringify(items, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = 'groups-selected.json';
      anchor.click();
      URL.revokeObjectURL(url);
      ok(`已导出 ${items.length} 个分组`);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** 批量删除：先删频道，再删分组。分组内的频道随分组一起删除。 */
  const removeSelected = async () => {
    const groupIds = selected;
    const channels = selectedChannels.filter((item) => !groupIds.includes(item.gid));
    if (groupIds.length === 0 && channels.length === 0) return;
    try {
      for (const item of channels) {
        await api('DELETE', `/groups/${item.gid}/channels/${item.cid}`);
      }
      for (const gid of groupIds) {
        await api('DELETE', `/groups/${gid}`);
      }
      const removed = [
        groupIds.length > 0 ? `${groupIds.length} 个分组` : '',
        channels.length > 0 ? `${channels.length} 个频道` : '',
      ]
        .filter(Boolean)
        .join('、');
      ok(`已删除 ${removed}`);
      cancelSelectAllChannels();
      setSelected([]);
      setSelectedChannels([]);
      setMulti(false);
      await reloadAll();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const openGroup = (group?: Group | GroupSummary) => {
    channelOpenSeqRef.current += 1;
    setOpeningChannel('');
    setGroupForm({
      form: group
        ? {
            id: group.id,
            name: group.name,
            mode: group.mode,
            access: group.access,
            format: group.format,
            headers: headersToText(group.headers),
            proxy: proxyForm(group.proxy),
            offlineOnFail: group.offline_on_fail === true,
            qualityMode: qualityModeOf(group.quality),
            quality: group.quality ?? null,
          }
        : {
            id: '',
            name: '',
            mode: 'proxy',
            access: 'public',
            format: 'hls',
            headers: '',
            proxy: emptyProxy(),
            offlineOnFail: false,
            qualityMode: '',
            quality: null,
          },
      prefetch: prefetchForm(group?.prefetch),
      isNew: !group,
    });
    setEffective(null);
  };

  const openChannel = async (gid: string, cid?: string) => {
    setScriptManagerOpen(false);
    const seq = ++channelOpenSeqRef.current;
    if (!cid) {
      setOpeningChannel('');
      void loadScripts();
      setChannelForm({
        gid,
        form: {
          id: '',
          name: '',
          url: '',
          logo: '',
          tvgId: '',
          tvgName: '',
          mode: '',
          originalMode: '',
          modeFromSource: false,
          upstream: 'static',
          script: '',
          scriptArg: '',
          scriptTtl: '30',
          livestream: false,
          timeshiftHours: '4',
          timeshiftMaxGb: '0',
          offlineOnFail: '',
          qualityMode: '',
          originalQualityMode: '',
          quality: null,
          headers: '',
          proxy: emptyProxy(),
          sourceId: '',
          syncFollow: true,
          originalFollow: true,
        },
        prefetch: prefetchForm(null),
        isNew: true,
      });
      setEffective(null);
      return;
    }
    const key = `${gid}/${cid}`;
    setOpeningChannel(key);
    try {
      const detail = await api<{ channel: Channel; effective: QualityEffective }>(
        'GET',
        `/groups/${gid}/channels/${cid}`,
      );
      if (seq !== channelOpenSeqRef.current) return;
      void loadScripts();
      const channel = detail.channel;
      const script = text(channel, 'resolver_script');
      setChannelForm({
        gid,
        form: {
          id: channel.id,
          name: channel.name,
          url: channel.url,
          logo: text(channel, 'logo') || text(channel, 'tvg_logo'),
          tvgId: text(channel, 'tvg_id'),
          tvgName: text(channel, 'tvg_name'),
          mode: channel.mode ?? '',
          originalMode: channel.mode ?? '',
          modeFromSource: text(channel, 'mode_source').startsWith('sync:'),
          upstream: script === '' ? 'static' : 'script',
          script,
          scriptArg: text(channel, 'resolver_arg'),
          scriptTtl: String(channel.resolver_ttl ?? 30),
          livestream: channel.livestream === true,
          timeshiftHours: String(channel.timeshift_hours ?? 4),
          timeshiftMaxGb: String(channel.timeshift_max_gb ?? 0),
          offlineOnFail:
            channel.offline_on_fail === true
              ? 'on'
              : channel.offline_on_fail === false
                ? 'off'
                : '',
          qualityMode: qualityModeOf(channel.quality),
          originalQualityMode: qualityModeOf(channel.quality),
          quality: channel.quality ?? null,
          headers: headersToText(channel.headers),
          proxy: proxyForm(channel.proxy),
          sourceId: channel.source_id ?? '',
          syncFollow: channel.sync_follow !== false,
          originalFollow: channel.sync_follow !== false,
        },
        prefetch: prefetchForm(channel.prefetch),
        isNew: false,
      });
      setEffective({ key, loading: false, error: false, data: detail.effective });
    } catch (error) {
      if (seq !== channelOpenSeqRef.current) return;
      err(error instanceof Error ? error.message : String(error));
    } finally {
      if (seq === channelOpenSeqRef.current) setOpeningChannel('');
    }
  };

  /** 打开排序视图前读取该组完整基础频道；弹窗需要全部频道才能派生顺序。 */
  const openSortView = async (group: GroupSummary) => {
    if (loadingSortView !== '') return;
    setLoadingSortView(group.id);
    try {
      let channels: Channel[] = [];
      let offset = 0;
      let total = Number.POSITIVE_INFINITY;
      while (channels.length < total) {
        const page = await fetchChannelPage({
          gid: group.id,
          order: 'base',
          offset,
          limit: 500,
        });
        total = page.total;
        if (page.items.length === 0) break;
        channels = [...channels, ...(page.items as unknown as Channel[])];
        offset = channels.length;
        if (!page.has_more) break;
      }
      setSortViewGroup({
        id: group.id,
        name: group.name,
        mode: group.mode,
        access: group.access,
        format: group.format,
        sort_view: group.sort_view ?? null,
        channels,
      });
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setLoadingSortView('');
    }
  };

  /** 任一项筛选生效。空状态文案与「清除筛选」按钮共用。 */
  const filtering =
    keywordTrimmed !== '' ||
    stateFilter !== '' ||
    sourceFilter !== '' ||
    groupFilter !== '' ||
    accessFilter !== '';
  const groupOptions = [
    { value: '', label: '全部分组' },
    ...groups.map((group) => ({
      value: group.id,
      label: group.name || group.id,
      desc: group.name !== '' && group.name !== group.id ? `[${group.id}]` : undefined,
    })),
  ];
  const accessOptions = [
    { value: '', label: '全部访问范围' },
    ...ACCESS.map((item) => ({ value: item.value, label: item.label })),
  ];
  const stateOptions = [
    { value: '', label: '全部状态' },
    { value: 'ok', label: '正常' },
    { value: 'error', label: '异常' },
    { value: 'exempt', label: '免检' },
    { value: 'none', label: '暂无结果' },
  ];
  const sourceOptions = [
    { value: '', label: '全部来源' },
    ...(meta?.sources ?? []).map((source) => ({
      value: source.id,
      label: source.name || source.id,
    })),
  ];

  /** 只使用匹配当前筛选键的查询结果；切换筛选后的首帧视为加载中。 */
  const activeQuery =
    queryMode && query && query.key === queryFilterKey ? query : null;
  const queryFirstPageLoading =
    queryMode && (activeQuery === null || (activeQuery.loading && activeQuery.items.length === 0));

  /** 查询模式按命中频道反推要显示的分组卡；只显示已有加载行的分组。 */
  const queryChannelsByGroup = useMemo(() => {
    const map = new Map<string, ChannelItem[]>();
    for (const item of activeQuery?.items ?? []) {
      const list = map.get(item.gid);
      if (list) list.push(item);
      else map.set(item.gid, [item]);
    }
    return map;
  }, [activeQuery?.items]);

  const queryFacets = useMemo(
    () =>
      new Map((activeQuery?.facets.groups ?? []).map((item) => [item.id, item.matched])),
    [activeQuery?.facets],
  );

  const visible = groups
    .filter((group) => {
      if (queryMode) {
        if (!queryChannelsByGroup.has(group.id)) return false;
        if (groupFilter !== '' && group.id !== groupFilter) return false;
        if (accessFilter !== '' && group.access !== accessFilter) return false;
        return true;
      }
      if (groupFilter !== '' && group.id !== groupFilter) return false;
      if (accessFilter !== '' && group.access !== accessFilter) return false;
      return true;
    })
    .map((group) => ({
      group,
      channels: queryMode
        ? queryChannelsByGroup.get(group.id) ?? []
        : channelCache[group.id]?.items ?? [],
    }));

  /** 全部频道数，含折叠与未加载项。 */
  const totalChannels = groups.reduce((sum, group) => sum + group.channel_total, 0);
  /** 当前可见范围内的频道数。查询模式用服务端匹配总数。 */
  const shownChannels = queryMode
    ? activeQuery?.total ?? 0
    : visible.reduce((sum, item) => sum + item.group.channel_total, 0);
  /** 当前可见分组里已展开的数量。 */
  const expandedVisible = visible.filter((item) => isExpanded(item.group.id)).length;
  const allVisibleExpanded = visible.length > 0 && expandedVisible === visible.length;
  const allVisibleCollapsed = visible.length > 0 && expandedVisible === 0;

  /** 只作用于当前可见（搜索或筛选结果）的分组。 */
  const setVisibleExpanded = (open: boolean) => {
    const ids = visible.map((item) => item.group.id);
    if (queryMode) {
      setSearchCollapsed(open ? [] : ids);
      return;
    }
    if (open) {
      setExpanded((current) => {
        const next = new Set([...current, ...ids]);
        return next.size === current.length ? current : [...next];
      });
    } else {
      const drop = new Set(ids);
      setExpanded((current) =>
        current.some((id) => drop.has(id)) ? current.filter((id) => !drop.has(id)) : current,
      );
    }
  };

  const clearFilters = () => {
    setKeyword('');
    setSettledKeyword('');
    setStateFilter('');
    setSourceFilter('');
    setGroupFilter('');
    setAccessFilter('');
    setSearchCollapsed([]);
  };
  const selectedLooseChannels = selectedChannels.filter((item) => !selected.includes(item.gid));
  const batchRuleRefs = selected.reduce(
    (sum, id) => sum + (groups.find((group) => group.id === id)?.match_rule_refs ?? 0),
    0,
  );
  const selectionText = [
    selected.length > 0 ? `${selected.length} 个分组` : '',
    selectedChannels.length > 0 ? `${selectedChannels.length} 个频道` : '',
  ]
    .filter(Boolean)
    .join('、');

  const batchGroupOptions = [
    {
      value: BATCH_NONE,
      label: '不修改分组工作模式',
      desc: '保持所选分组的当前模式。',
    },
    ...modeOptions(),
  ];

  const batchChannelOptions = [
    {
      value: BATCH_NONE,
      label: '不修改频道工作模式',
      desc: '保持所选频道的当前设置。',
    },
    {
      value: '',
      label: '跟随分组',
      desc: '清除频道单独设置的工作模式。',
    },
    ...modeOptions(),
  ];

  const batchModeChanged =
    batchMode !== null &&
    ((selected.length > 0 && batchMode.group !== BATCH_NONE) ||
      (selectedChannels.length > 0 && batchMode.channel !== BATCH_NONE));

  const applyBatchMode = async () => {
    if (!batchMode || batchBusy) return;
    const groupIds = batchMode.group === BATCH_NONE ? [] : selected;
    const channelTargets = batchMode.channel === BATCH_NONE ? [] : selectedChannels;
    if (groupIds.length === 0 && channelTargets.length === 0) return;
    setBatchBusy(true);
    try {
      for (const gid of groupIds) {
        await api('PUT', `/groups/${gid}`, { mode: batchMode.group });
      }
      for (const item of channelTargets) {
        await api('PUT', `/groups/${item.gid}/channels/${item.cid}`, {
          mode: batchMode.channel === '' ? null : batchMode.channel,
        });
      }
      const changed = [
        groupIds.length > 0 ? `${groupIds.length} 个分组` : '',
        channelTargets.length > 0 ? `${channelTargets.length} 个频道` : '',
      ]
        .filter(Boolean)
        .join('、');
      ok(`已修改 ${changed} 的工作模式`);
      setBatchMode(null);
      cancelSelectAllChannels();
      setSelected([]);
      setSelectedChannels([]);
      await reloadAll();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
      await reloadAll();
    } finally {
      setBatchBusy(false);
    }
  };

  const head = (
      <PageHead icon="groups" title="分组管理" sub="管理直播分组与频道">
        <button
          className="ghost"
          title="重新读取分组、频道、探测状态与来源名称"
          disabled={loading || refreshing}
          onClick={() => void refresh()}
        >
          <Icon name="refresh" size={14} />
          {refreshing ? '刷新中…' : '刷新'}
        </button>
        <button
          className="ghost"
          title="从 M3U 文本导入分组与频道"
          onClick={() => {
            setImporting({ kind: 'm3u', force: false });
            setImportText('');
          }}
        >
          <Icon name="upload" size={14} />
          M3U 导入
        </button>
        <button
          className="ghost"
          title="从 JSON 追加分组；同 ID 的分组会跳过"
          onClick={() => {
            setImporting({ kind: 'json', force: false });
            setImportText('');
          }}
        >
          <Icon name="folder" size={14} />
          JSON 导入
        </button>
        <button
          className="ghost"
          title="从 JSON 覆盖分组；同 ID 的分组会整体替换"
          onClick={() => {
            setImporting({ kind: 'json', force: true });
            setImportText('');
          }}
        >
          <Icon name="folder" size={14} />
          JSON 覆盖
        </button>
        <button
          className="ghost"
          title="导出全部分组与频道为 JSON"
          onClick={() => void exportAll()}
        >
          <Icon name="download" size={14} />
          导出全部
        </button>
        <button
          className="ghost"
          title={multi ? '退出批量选择模式' : '进入批量选择模式，可批量改模式、导出或删除'}
          aria-pressed={multi}
          onClick={() => {
            cancelSelectAllChannels();
            setMulti(!multi);
            setSelected([]);
            setSelectedChannels([]);
          }}
        >
          <Icon name="check" size={14} />
          多选
        </button>
        <button title="新建一个分组" onClick={() => openGroup()}>
          <Icon name="plus" size={14} />
          新建分组
        </button>
      </PageHead>
  );

  if (loading) {
    return (
      <>
        {head}
        <Loading />
        {node}
      </>
    );
  }

  return (
    <>
      {head}

      <div
        className="filter-bar"
        aria-busy={queryMode && (activeQuery === null || activeQuery.loading) ? true : undefined}
      >
        <input
          className="search"
          aria-label="搜索频道"
          title="按频道 ID、频道名称或源地址筛选"
          placeholder="搜索频道 ID、名称或源地址"
          value={keyword}
          onChange={(event) => setKeyword(event.target.value)}
        />
        <Select
          ariaLabel="按分组筛选"
          title="按分组筛选；可输入名称搜索"
          value={groupFilter}
          options={groupOptions}
          onChange={setGroupFilter}
          searchable
          searchPlaceholder="搜索分组名称"
          width={220}
        />
        <Select
          ariaLabel="按访问范围筛选"
          title="按访问范围筛选"
          value={accessFilter}
          options={accessOptions}
          onChange={setAccessFilter}
          width={160}
        />
        <Select
          ariaLabel="按质量状态筛选"
          title="按频道检测状态筛选"
          value={stateFilter}
          options={stateOptions}
          onChange={setStateFilter}
          width={150}
        />
        {sourceOptions.length > 2 && (
          <Select
            ariaLabel="按来源筛选"
            title="按订阅来源筛选"
            value={sourceFilter}
            options={sourceOptions}
            onChange={setSourceFilter}
            width={170}
          />
        )}
        {filtering && (
          <button className="ghost" title="清除全部筛选条件" onClick={clearFilters}>
            <Icon name="close" size={14} />
            清除筛选
          </button>
        )}
        {visible.length > 0 && (
          <div className="row">
            <button
              className="ghost"
              title="展开当前筛选结果中的全部分组"
              aria-disabled={allVisibleExpanded}
              onClick={() => setVisibleExpanded(true)}
            >
              <Icon name="down" size={14} />
              全部展开
            </button>
            <button
              className="ghost"
              title="收起当前筛选结果中的全部分组"
              aria-disabled={allVisibleCollapsed}
              onClick={() => setVisibleExpanded(false)}
            >
              <Icon name="up" size={14} />
              全部收起
            </button>
          </div>
        )}
        {queryMode && (activeQuery === null || activeQuery.loading) && visible.length > 0 && (
          <span className="muted">筛选中…</span>
        )}
        {groups.length > 0 && (
          <span className="muted filter-count" aria-live="polite">
            {queryMode
              ? activeQuery
                ? `匹配 ${activeQuery.facets.total_groups} 个分组 · ${activeQuery.total} 个频道${
                    activeQuery.items.length < activeQuery.total
                      ? ` · 已加载 ${activeQuery.items.length}`
                      : ''
                  }`
                : '筛选中…'
              : filtering
                ? `显示 ${visible.length} / ${groups.length} 个分组 · ${shownChannels} 个频道 · 已展开 ${expandedVisible} 组`
                : `共 ${groups.length} 个分组 · ${totalChannels} 个频道 · 已展开 ${expandedVisible} 组`}
          </span>
        )}
      </div>

      {queryFirstPageLoading && (
        <Card>
          <Loading compact text="正在筛选频道…" />
        </Card>
      )}

      {visible.length === 0 && !queryFirstPageLoading && (
          <Card>
            <Empty
              icon="groups"
              text={
                groups.length === 0
                  ? '还没有分组。点「新建分组」创建，或用 M3U 导入现有清单。'
                  : queryMode && activeQuery?.error
                    ? `筛选失败：${activeQuery.error}`
                    : '没有匹配的分组或频道。'
              }
              action={
                groups.length === 0 ? (
                  <div className="row">
                    <button
                      className="ghost"
                      onClick={() => {
                        setImporting({ kind: 'm3u', force: false });
                        setImportText('');
                      }}
                    >
                      <Icon name="upload" size={14} />
                      M3U 导入
                    </button>
                    <button onClick={() => openGroup()}>
                      <Icon name="plus" size={14} />
                      新建分组
                    </button>
                  </div>
                ) : queryMode && activeQuery?.error ? (
                  <button
                    className="ghost"
                    onClick={() => setQueryReload((value) => value + 1)}
                  >
                    <Icon name="refresh" size={14} />
                    重试
                  </button>
                ) : (
                  <button className="ghost" onClick={clearFilters}>
                    <Icon name="close" size={14} />
                    清除筛选
                  </button>
                )
              }
            />
          </Card>
        )}

      {visible.map(({ group, channels }) => {
        const hasView = group.view_summary.has_view;
        const viewSummary = group.view_summary;
        const queryMatched = queryMode ? queryFacets.get(group.id) ?? channels.length : null;
        const cache = queryMode ? null : channelCache[group.id];
        const groupError = queryMode ? activeQuery?.error ?? '' : cache?.error ?? '';
        const groupLoading = queryMode
          ? Boolean(activeQuery?.loading && channels.length === 0)
          : !cache || (!cache.ready && cache.error === '');
        const loadingMore = queryMode
          ? Boolean(activeQuery?.loadingMore)
          : Boolean(cache?.loadingMore);
        const groupTotal = queryMode
          ? queryMatched ?? group.channel_total
          : cache?.total ?? group.channel_total;
        const groupIndex = groups.indexOf(group);
        const isExpandedGroup = isExpanded(group.id);
        const panelId = `group-channels-${encodeURIComponent(group.id)}`;
        const qualitySummary = group.quality_summary;
        const counts = { tested: qualitySummary.tested, valid: qualitySummary.valid };
        const exemptInGroup = qualitySummary.exempt;
        const hasQualityCandidates =
          group.channel_total > 0 && exemptInGroup < group.channel_total;
        const failureHidePossible =
          group.offline_on_fail === true &&
          (qualityEnabled === false
            ? healthEnabled
            : qualityEnabled === true
              ? hasQualityCandidates
              : healthEnabled || hasQualityCandidates);
        return (
          <div
            className={`card flush group-card${isExpandedGroup ? '' : ' collapsed'}${
              dragging === group.id ? ' dragging' : ''
            }${multi && selected.includes(group.id) ? ' selected' : ''}`}
            key={group.id}
            onDragOver={(event) => {
              if (sortLockedByFilter || dragging === '') return;
              event.preventDefault();
              if (dragging === group.id) {
                markDrop(groupDropRef, null);
                return;
              }
              markDrop(groupDropRef, event.currentTarget, afterMidpoint(event));
            }}
            onDragLeave={(event) => {
              if (event.currentTarget.contains(event.relatedTarget as Node | null)) {
                return;
              }
              if (groupDropRef.current?.el === event.currentTarget) {
                markDrop(groupDropRef, null);
              }
            }}
            onDrop={(event) => {
              event.preventDefault();
              if (
                !sortLockedByFilter &&
                dragging !== '' &&
                dragging !== group.id
              ) {
                moveGroupTo(dragging, group.id, afterMidpoint(event));
              }
              setDragging('');
              markDrop(groupDropRef, null);
            }}
          >
            <div
              className="group-head"
              onPointerDown={(event) => {
                headPress.current = event.target;
              }}
              onClick={(event) => {
                // 只响应空白处与标题。控件和悬停说明保持原行为。
                // 按下与松开跨元素时，click 的目标是共同祖先，所以要同时看起点。
                const pressed = headPress.current;
                headPress.current = null;
                if (hitsControl(event.target) || hitsControl(pressed)) {
                  return;
                }
                toggleCollapsed(group.id);
              }}
            >
              <span
                className={`grip${sortLockedByFilter ? ' locked' : ''}`}
                draggable={!sortLockedByFilter}
                title={sortLockedByFilter ? '先清除筛选再调整顺序' : '拖动排序'}
                onDragStart={(event) => {
                  if (sortLockedByFilter) {
                    event.preventDefault();
                    return;
                  }
                  setDragging(group.id);
                  event.dataTransfer.effectAllowed = 'move';
                  // Firefox 需要写入数据才会开始拖动。
                  event.dataTransfer.setData('text/plain', group.id);
                  dragGhost(event, group.name || group.id, `[${group.id}]`);
                }}
                onDragEnd={() => {
                  setDragging('');
                  markDrop(groupDropRef, null);
                }}
              >
                <Icon name="grip" size={14} />
              </span>
              {multi && (
                <input
                  type="checkbox"
                  style={{ width: 'auto', height: 'auto' }}
                  title="选择分组"
                  aria-label={`选择分组 ${group.name || group.id}`}
                  checked={selected.includes(group.id)}
                  onChange={() => toggleSelected(group.id)}
                />
              )}
              <Icon name="folder" size={15} className="folder" />
              <span className="gname">{group.name || group.id}</span>
              <span className="gid">[{group.id}]</span>
              <div className="group-meta">
                {group.source_id ? (
                  <HoverTip text="这个分组由托管源同步生成。断开订阅后，分组和频道保留为本地内容。">
                    <Badge tone="info">
                      来源：{sourceNames[group.source_id] ?? group.source_id}
                    </Badge>
                  </HoverTip>
                ) : (
                  <Badge tone="muted">本地</Badge>
                )}
                {failureHidePossible && (
                  <HoverTip
                    text={
                      qualityEnabled === false
                        ? '全局质量检测已关闭；手工频道健康探测失败后按此开关从订阅隐藏。'
                        : qualityEnabled === true
                          ? '组内参与质量检测的手工频道失败后从订阅隐藏。显式免检不探测；同步频道由质量准入移出。'
                          : '全局质量检测状态未知；健康探测开启时手工频道失败后按此开关从订阅隐藏。'
                    }
                  >
                    <Badge tone="warn">失败隐藏</Badge>
                  </HoverTip>
                )}
                <HoverTip text={modeTip(group.mode)}>
                  <span className={`badge mode ${group.mode}`}>{modeCode(group.mode)}</span>
                </HoverTip>
                {qualityEnabled !== true ? (
                  <HoverTip
                    text={
                      qualityEnabled === false
                        ? `全局质量检测已关闭；组内显式免检 ${exemptInGroup} 个。本组设置保留，开启后生效。`
                        : '全局质量检测状态未知；本组设置保留。'
                    }
                  >
                    <Badge tone="muted">
                      {qualityEnabled === false ? '质量检测已关闭' : '质量检测状态未知'}
                    </Badge>
                  </HoverTip>
                ) : (
                  <>
                    {counts.tested > 0 && (
                      <HoverTip
                        text={`已测 ${counts.tested} 个频道；合格 ${counts.valid} 个。未测频道不计入。`}
                      >
                        <span className={`badge ${counts.valid === counts.tested ? 'ok' : 'warn'}`}>
                          合格 {counts.valid} / {counts.tested}
                        </span>
                      </HoverTip>
                    )}
                    {exemptInGroup > 0 ? (
                      <HoverTip text="显式免检频道不参与质量检测。合格分母不含免检频道。">
                        <Badge tone="muted">免检 {exemptInGroup}</Badge>
                      </HoverTip>
                    ) : group.quality?.enabled === true ? (
                      <HoverTip text="本组频道必检，除非更具体的频道设为免检。">
                        <Badge tone="info">必检</Badge>
                      </HoverTip>
                    ) : group.quality?.enabled === false ? (
                      <HoverTip text="本组及继承本值的频道不参与质量检测。更具体的频道可设为必检。">
                        <Badge tone="muted">免检</Badge>
                      </HoverTip>
                    ) : null}
                  </>
                )}
                <span
                  className="count"
                  title={
                    queryMode
                      ? `匹配 ${queryMatched ?? 0} 个频道，共 ${group.channel_total} 个`
                      : undefined
                  }
                >
                  {queryMode
                    ? `匹配 ${queryMatched ?? 0} / 共 ${group.channel_total} 频道`
                    : `${group.channel_total} 频道`}
                </span>
                {viewSummary.has_view && viewSummary.unmatched_items > 0 ? (
                  <HoverTip
                    text={`排序视图有 ${viewSummary.unmatched_items} 个名称项未匹配频道；点「排序视图」查看。`}
                  >
                    <Badge tone="warn">视图未匹配 {viewSummary.unmatched_items} 项</Badge>
                  </HoverTip>
                ) : null}
                {sameNameBadge(group.same_name_summary) !== '' ? (
                  <HoverTip text="同名副本在订阅里的顺序和数量由「订阅输出」中的同名规则决定。点「订阅输出」查看或修改。">
                    <Badge tone="info">{sameNameBadge(group.same_name_summary)}</Badge>
                  </HoverTip>
                ) : null}
                {(group.same_name_summary?.unmatched_overrides ?? 0) > 0 ? (
                  <HoverTip text="同名规则有名称项在当前分组没有匹配频道；点「订阅输出」查看。">
                    <Badge tone="warn">同名规则未匹配 {group.same_name_summary?.unmatched_overrides} 项</Badge>
                  </HoverTip>
                ) : null}
              </div>
              <div className="ops">
                {multi && (
                  <GroupChannelSelectAll
                    name={group.name || group.id}
                    total={group.channel_total}
                    selectedCount={selectedCountByGroup.get(group.id) ?? 0}
                    busy={selectingAllGroup === group.id}
                    disabled={selectingAllGroup !== ''}
                    onChange={() => void toggleGroupChannels(group)}
                  />
                )}
                {!multi && (
                  <>
                    <div className="sort-group" role="group" aria-label="调整分组顺序">
                      <button
                        className="icon-btn"
                        disabled={sortLockedByFilter || groupIndex === 0}
                        title={sortLockedByFilter ? '先清除筛选再调整顺序' : '置顶分组'}
                        aria-label="置顶分组"
                        onClick={() => moveGroupTo(group.id, null)}
                      >
                        <Icon name="pin" size={12} />
                      </button>
                      <button
                        className="icon-btn"
                        disabled={sortLockedByFilter || groupIndex <= 0}
                        title={sortLockedByFilter ? '先清除筛选再调整顺序' : '上移分组'}
                        aria-label="上移分组"
                        onClick={() => moveGroup(group.id, -1)}
                      >
                        <Icon name="up" size={12} />
                      </button>
                      <button
                        className="icon-btn"
                        disabled={
                          sortLockedByFilter || groupIndex < 0 || groupIndex >= groups.length - 1
                        }
                        title={sortLockedByFilter ? '先清除筛选再调整顺序' : '下移分组'}
                        aria-label="下移分组"
                        onClick={() => moveGroup(group.id, 1)}
                      >
                        <Icon name="down" size={12} />
                      </button>
                    </div>
                    <button
                      className="chip icon-only"
                      title={
                        group.access === 'archived'
                          ? '归档分组已停播，不提供订阅链接'
                          : '复制该分组的 M3U 链接'
                      }
                      aria-label={
                        group.access === 'archived'
                          ? '归档分组已停播，不提供订阅链接'
                          : '复制该分组的 M3U 链接'
                      }
                      disabled={group.access === 'archived'}
                      onClick={() => void copyGroupPlaylist(group)}
                    >
                      <Icon name="copy" size={13} />
                    </button>
                    <button
                      className="chip"
                      aria-label="编辑分组"
                      onClick={() => openGroup(group)}
                    >
                      编辑
                    </button>
                    <button
                      className="chip"
                      title={
                        viewSummary.has_view
                          ? `排序视图：置顶/置底共 ${viewSummary.item_count} 项，显式排序 ${viewSummary.matched_channels} 个频道，其余 ${viewSummary.remainder_channels} 个自动顺延`
                          : '按频道名称设置分组的显示顺序'
                      }
                      aria-label={`编辑排序视图 ${group.name || group.id}`}
                      disabled={loadingSortView === group.id}
                      onClick={() => void openSortView(group)}
                    >
                      <Icon name="grip" size={12} />
                      {loadingSortView === group.id ? '读取中…' : '排序视图'}
                    </button>
                    <button
                      className="chip"
                      title="设置同名规则，查看每个用户实际收到的订阅频道"
                      aria-label={`订阅输出 ${group.name || group.id}`}
                      onClick={() => setOutputGroup(group)}
                    >
                      订阅输出
                    </button>
                    {group.source_id && (
                      <button
                        className="chip"
                        title="断开来源关系，内容保留"
                        onClick={() => void detach('group', group.id)}
                      >
                        <Icon name="link" size={12} />
                        断开订阅
                      </button>
                    )}
                    <button
                      className="chip primary"
                      aria-label="新增频道"
                      onClick={() => void openChannel(group.id)}
                    >
                      <Icon name="plus" size={13} />
                      频道
                    </button>
                    <button
                      className="chip danger-text"
                      title="删除这个分组"
                      aria-label={`删除分组 ${group.name || group.id}`}
                      onClick={() =>
                        setRemoving({
                          kind: 'group',
                          gid: group.id,
                          label: group.name || group.id,
                          refs: group.match_rule_refs ?? 0,
                        })
                      }
                    >
                      <Icon name="trash" size={12} />
                      删除
                    </button>
                  </>
                )}
                <button
                  className="icon-btn chev"
                  title={isExpandedGroup ? '折叠分组' : '展开分组'}
                  aria-label={`${isExpandedGroup ? '折叠' : '展开'}分组 ${group.name || group.id}`}
                  aria-expanded={isExpandedGroup}
                  aria-controls={isExpandedGroup ? panelId : undefined}
                  onClick={() => toggleCollapsed(group.id)}
                >
                  <Icon name="down" size={13} className={isExpandedGroup ? '' : 'folded'} />
                </button>
              </div>
            </div>

            {isExpandedGroup && (
              <div
                className="group-channels"
                id={panelId}
                aria-busy={groupLoading || loadingMore ? true : undefined}
              >
                {groupLoading && channels.length === 0 && (
                  <Loading compact text="正在读取频道…" />
                )}
                {!groupLoading && groupError !== '' && channels.length === 0 && (
                  <div className="ch-empty">
                    读取失败：{groupError}{' '}
                    <button
                      className="ghost"
                      type="button"
                      onClick={() => {
                        if (queryMode) setQueryReload((value) => value + 1);
                        else void loadGroupChannels(group.id, { force: true });
                      }}
                    >
                      重试
                    </button>
                  </div>
                )}
                {channels.map((channel, channelIndex) => {
                  const viewRole = channel.view_role ?? undefined;
                  const menuKey = `${group.id}/${channel.id}`;
                  const exemptLayer = channel.probe.exempt_layer ?? undefined;
                  const qualityResult = channel.probe.quality ?? undefined;
                  const probe = channelProbeStatus(
                    channel.probe,
                    qualityEnabled,
                    healthEnabled,
                  );
                  const effectiveMode = channel.effective_mode;
                  const modeDiff = channel.mode_differs;
                  const allTracks = channel.all_tracks;
                  const local = channel.play_url;
                  const canOrder = !hasView && !sortLockedByFilter;
                  const atLast = channelIndex >= channels.length - 1;
                  const lastOverall = atLast && channels.length >= groupTotal;
                  return (
                    <div
                      className={`ch-row${multi ? ' selectable' : ''}${
                        isChannelSelected(group.id, channel.id) ? ' selected' : ''
                      }${
                        canOrder &&
                        draggingChannel?.gid === group.id &&
                        draggingChannel.cid === channel.id
                          ? ' dragging'
                          : ''
                      }`}
                      key={channel.id}
                      onClickCapture={(event) => {
                        if (!multi) return;
                        if (hitsChannelControl(event.target)) return;
                        toggleChannelSelected(group.id, channel.id);
                      }}
                      onDragOver={(event) => {
                        if (!canOrder || draggingChannel?.gid !== group.id) return;
                        if (draggingChannel.cid === channel.id) {
                          markDrop(channelDropRef, null);
                          return;
                        }
                        event.preventDefault();
                        markDrop(channelDropRef, event.currentTarget, afterMidpoint(event));
                      }}
                      onDragLeave={(event) => {
                        if (!canOrder) return;
                        if (event.currentTarget.contains(event.relatedTarget as Node | null)) {
                          return;
                        }
                        if (channelDropRef.current?.el === event.currentTarget) {
                          markDrop(channelDropRef, null);
                        }
                      }}
                      onDrop={(event) => {
                        // 分组拖动交给外层分组卡处理；这里只接频道拖动。
                        if (!canOrder || !draggingChannel) return;
                        event.preventDefault();
                        if (draggingChannel.gid === group.id) {
                          moveChannelTo(
                            group.id,
                            draggingChannel.cid,
                            channel.id,
                            afterMidpoint(event),
                          );
                        }
                        setDraggingChannel(null);
                        markDrop(channelDropRef, null);
                      }}
                    >
                      {hasView ? (
                        <span
                          className="grip locked"
                          title={
                            viewRole
                              ? '由排序视图管理：在排序视图里调整'
                              : '由排序视图管理：未列入视图的频道自动顺延，保持基础顺序'
                          }
                        >
                          <Icon name="grip" size={13} />
                        </span>
                      ) : sortLockedByFilter ? (
                        <span className="grip locked" title="先清除筛选再调整顺序">
                          <Icon name="grip" size={13} />
                        </span>
                      ) : (
                        <span
                          className="grip"
                          draggable
                          title="拖动排序"
                          onDragStart={(event) => {
                            setDraggingChannel({ gid: group.id, cid: channel.id });
                            markDrop(channelDropRef, null);
                            event.dataTransfer.effectAllowed = 'move';
                            // Firefox 需要写入数据才会开始拖动。
                            event.dataTransfer.setData('text/plain', channel.id);
                            dragGhost(event, channel.name || channel.id, `[${channel.id}]`);
                          }}
                          onDragEnd={() => {
                            setDraggingChannel(null);
                            markDrop(channelDropRef, null);
                          }}
                        >
                          <Icon name="grip" size={13} />
                        </span>
                      )}
                      {multi && (
                        <input
                          className="ch-select"
                          type="checkbox"
                          title="选择频道"
                          aria-label={`选择频道 ${channel.name || channel.id}`}
                          checked={isChannelSelected(group.id, channel.id)}
                          onChange={() => toggleChannelSelected(group.id, channel.id)}
                        />
                      )}
                      <span
                        className={`dot ${probe.dot}`}
                        role="img"
                        aria-label={probe.tip}
                        title={probe.tip}
                      />
                      <div className="ch-main">
                        <div className="ch-name">
                          <span>{channel.name || channel.id}</span>
                          <span className="cid">[{channel.id}]</span>
                          {channel.livestream === true && <Badge tone="info">回看</Badge>}
                          {allTracks && <Badge tone="muted">全部轨道</Badge>}
                        </div>
                        <div className="ch-url">{channel.url}</div>
                        <div className="ch-url local">
                          {local}
                          {effectiveMode === 'passthrough' && <Badge tone="warn">直通</Badge>}
                        </div>
                        <div className="ch-badges">
                          {hasView && (viewRole === 'top' || viewRole === 'bottom') && (
                            <HoverTip
                              text={
                                viewRole === 'top'
                                  ? '由排序视图排在其余频道之前。'
                                  : '由排序视图排在其余频道之后。'
                              }
                            >
                              <Badge tone="info">视图排序</Badge>
                            </HoverTip>
                          )}
                          {channel.source_id ? (
                            <HoverTip
                              text={
                                channel.sync_follow === false
                                  ? FIXED_HINT
                                  : `正在跟随来源。${FOLLOW_HINT}`
                              }
                            >
                              <Badge tone={channel.sync_follow === false ? 'warn' : 'info'}>
                                来源：{sourceNames[channel.source_id] ?? channel.source_id}
                                {channel.sync_follow === false ? ' · 固定' : ' · 跟随'}
                              </Badge>
                            </HoverTip>
                          ) : (
                            <Badge tone="muted">本地</Badge>
                          )}
                          {modeDiff && effectiveMode !== 'passthrough' && (
                            <HoverTip text={modeTip(effectiveMode)}>
                              <Badge tone="muted">{modeCode(effectiveMode)}</Badge>
                            </HoverTip>
                          )}
                          {channel.has_tvg_id && <Badge tone="muted">tvg-id</Badge>}
                          {channel.has_logo && <Badge tone="muted">台标</Badge>}
                          <PrefetchBadge raw={channel.prefetch} />
                          {qualityEnabled === true && !exemptLayer ? (
                            <QualityBadges
                              result={qualityResult}
                              latestRunId={qualityLastRunId}
                              onClick={
                                multi
                                  ? undefined
                                  : () => {
                                      window.location.hash = `#/quality/results?gid=${encodeURIComponent(
                                        group.id,
                                      )}&cid=${encodeURIComponent(channel.id)}`;
                                    }
                              }
                            />
                          ) : null}
                        </div>
                      </div>
                      {!multi && (
                        <div className="ch-ops">
                          {!hasView && (
                            <div className="sort-group" role="group" aria-label="调整频道顺序">
                              <button
                                className="icon-btn"
                                disabled={!canOrder || channelIndex === 0}
                                title={!canOrder ? '先清除筛选再调整顺序' : '置顶频道'}
                                aria-label="置顶频道"
                                onClick={() => moveChannelTo(group.id, channel.id, null)}
                              >
                                <Icon name="pin" size={12} />
                              </button>
                              <button
                                className="icon-btn"
                                disabled={!canOrder || channelIndex === 0}
                                title={!canOrder ? '先清除筛选再调整顺序' : '上移频道'}
                                aria-label="上移频道"
                                onClick={() => moveChannel(group.id, channel.id, -1)}
                              >
                                <Icon name="up" size={12} />
                              </button>
                              <button
                                className="icon-btn"
                                disabled={!canOrder || lastOverall}
                                title={!canOrder ? '先清除筛选再调整顺序' : '下移频道'}
                                aria-label="下移频道"
                                onClick={() => moveChannel(group.id, channel.id, 1)}
                              >
                                <Icon name="down" size={12} />
                              </button>
                            </div>
                          )}
                          <PreviewButton
                            request={{
                              kind: 'channel',
                              gid: group.id,
                              cid: channel.id,
                              name: channel.name || channel.id,
                              mode:
                                typeof effectiveMode === 'string'
                                  ? effectiveMode
                                  : undefined,
                              groupName: group.name,
                              archived: group.access === 'archived',
                            }}
                            onOpen={setPreviewRequest}
                            disabled={channel.url.trim() === ''}
                            reason={
                              channel.url.trim() === '' ? '该频道没有地址' : undefined
                            }
                          />
                          <button
                            className="chip icon-only"
                            title="复制播放地址"
                            aria-label="复制播放地址"
                            onClick={() => void copy(local, '播放地址')}
                          >
                            <Icon name="copy" size={13} />
                          </button>
                          {!exemptLayer ? (
                            <button
                              className="chip"
                              title="立即校验这个频道。使用已保存的质量规则。"
                              disabled={checkingQuality === menuKey || preparingQuality !== ''}
                              onClick={() =>
                                void openQualityConfirm(
                                  group.id,
                                  channel.id,
                                  channel.name || channel.id,
                                  !channel.source_id,
                                  channel.sync_follow === false,
                                )
                              }
                            >
                              {checkingQuality === menuKey
                                ? '已排入…'
                                : preparingQuality === menuKey
                                  ? '读取中…'
                                  : '校验'}
                            </button>
                          ) : null}
                          <button
                            className="chip"
                            aria-label="编辑频道"
                            disabled={openingChannel === menuKey}
                            onClick={() => void openChannel(group.id, channel.id)}
                          >
                            {openingChannel === menuKey ? '读取中…' : '编辑'}
                          </button>
                          {channel.source_id && (
                            <button
                              className="chip"
                              title="断开来源关系，内容保留"
                              onClick={() => void detach('channel', group.id, channel.id)}
                            >
                              <Icon name="link" size={12} />
                              断开订阅
                            </button>
                          )}
                          {effectiveMode === 'dash' && (
                            <button
                              className="chip"
                              title="查看轨道"
                              aria-label="查看 DASH 轨道"
                              onClick={() => void showTracks(group.id, channel.id)}
                            >
                              <Icon name="search" size={12} />
                              轨道
                            </button>
                          )}
                          <button
                            className="chip danger-text"
                            title="删除这个频道"
                            aria-label={`删除频道 ${channel.name || channel.id}`}
                            onClick={() =>
                              setRemoving({
                                kind: 'channel',
                                gid: group.id,
                                cid: channel.id,
                                label: channel.name || channel.id,
                                synced: Boolean(channel.source_id),
                              })
                            }
                          >
                            <Icon name="trash" size={12} />
                            删除
                          </button>
                        </div>
                      )}
                    </div>
                  );
                })}

                {!queryMode &&
                  cache?.ready &&
                  channels.length === 0 &&
                  groupTotal === 0 && (
                    <div className="ch-empty">这个分组还没有频道。</div>
                  )}
                {!queryMode && channels.length > 0 && channels.length < groupTotal && (
                  <div className="ch-empty">
                    <span className="muted">
                      已显示 {channels.length} / {groupTotal} 个频道
                    </span>{' '}
                    {cache?.error ? (
                      <>
                        <span className="muted">加载失败：{cache.error}</span>{' '}
                        <button
                          className="ghost"
                          type="button"
                          onClick={() => void loadGroupChannels(group.id, { append: true })}
                        >
                          重试
                        </button>
                      </>
                    ) : (
                      <button
                        className="ghost"
                        type="button"
                        disabled={loadingMore}
                        onClick={() => void loadGroupChannels(group.id, { append: true })}
                      >
                        {loadingMore ? '加载中…' : '加载更多'}
                      </button>
                    )}
                  </div>
                )}
              </div>
            )}
          </div>
        );
      })}

      {queryMode && activeQuery && activeQuery.items.length > 0 && (activeQuery.hasMore || activeQuery.error) && (
        <div className="ch-empty">
          <span className="muted">
            已加载 {activeQuery.items.length} / {activeQuery.total} 个匹配频道
          </span>{' '}
          {activeQuery.error ? (
            <>
              <span className="muted">加载失败：{activeQuery.error}</span>{' '}
              <button
                className="ghost"
                type="button"
                onClick={() => {
                  if (activeQuery.errorFromMore) void loadMoreQuery();
                  else setQueryReload((value) => value + 1);
                }}
              >
                重试
              </button>
            </>
          ) : (
            <button
              className="ghost"
              type="button"
              disabled={Boolean(activeQuery.loadingMore)}
              onClick={() => void loadMoreQuery()}
            >
              {activeQuery.loadingMore ? '加载中…' : '加载更多'}
            </button>
          )}
        </div>
      )}

      {multi && (selected.length > 0 || selectedChannels.length > 0) && (
        <div className="batch-bar" role="region" aria-label="批量操作">
          <div className="batch-info">
            <Icon name="check" size={14} />
            <span aria-live="polite">已选 {selectionText}</span>
          </div>
          <div className="row">
            <button
              className="chip"
              title="退出多选并清除选择"
              onClick={() => {
                cancelSelectAllChannels();
                setMulti(false);
                setSelected([]);
                setSelectedChannels([]);
              }}
            >
              退出多选
            </button>
            {selected.length > 0 && (
              <button
                className="chip"
                title="导出已选分组为 JSON"
                onClick={() => void exportSelected()}
              >
                <Icon name="download" size={12} />
                批量导出
              </button>
            )}
            <button
              className="chip"
              title="批量修改所选分组或频道的工作模式"
              onClick={() => setBatchMode({ group: BATCH_NONE, channel: BATCH_NONE })}
            >
              <Icon name="edit" size={12} />
              修改工作模式
            </button>
            <button
              className="chip danger-text"
              title="删除已选分组与频道"
              onClick={() => setConfirmBatch(true)}
            >
              <Icon name="trash" size={12} />
              批量删除
            </button>
          </div>
        </div>
      )}

      {groupForm && (
        <Modal
          title={groupForm.isNew ? '新建分组' : '编辑分组'}
          onClose={() => setGroupForm(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setGroupForm(null)}>
                取消
              </button>
              <button onClick={() => void saveGroup()}>保存</button>
            </>
          }
        >
          <Field
            label="分组 ID"
            tip="用于订阅地址。建成后不能修改。"
            hint="建成后不能改。"
          >
            <input
              value={groupForm.form.id}
              disabled={!groupForm.isNew}
              placeholder="如 cctv"
              onChange={(event) =>
                setGroupForm({ ...groupForm, form: { ...groupForm.form, id: event.target.value } })
              }
            />
          </Field>
          <Field label="显示名称" tip="面板与播放器里显示的分组名称。">
            <input
              value={groupForm.form.name}
              placeholder="如 央视频道"
              onChange={(event) =>
                setGroupForm({ ...groupForm, form: { ...groupForm.form, name: event.target.value } })
              }
            />
          </Field>
          <div className="fields">
            <Field
              label="工作模式"
              tip="PROXY 兼容性最好。302 与 PASSTHROUGH 由播放器直连源，不经过本机。"
            >
              <Select
                ariaLabel="工作模式"
                value={groupForm.form.mode}
                options={modeOptions()}
                onChange={(next) =>
                  setGroupForm({
                    ...groupForm,
                    form: { ...groupForm.form, mode: next },
                  })
                }
                width={200}
              />
            </Field>
            <Field label="内容格式" tip="选择下发给播放器的清单格式。">
              <Select
                ariaLabel="内容格式"
                value={groupForm.form.format}
                options={FORMATS}
                onChange={(next) =>
                  setGroupForm({
                    ...groupForm,
                    form: { ...groupForm.form, format: next },
                  })
                }
                width={160}
              />
            </Field>
          </div>
          {(() => {
            const current = groups.find((group) => group.id === groupForm.form.id);
            const explicit = current?.mode_summary.explicit ?? 0;
            return (
              <>
                {explicit > 0 && (
                  <p className="hint">
                    {explicit} 个频道使用单独设置的模式，不受分组修改影响。
                  </p>
                )}
              </>
            );
          })()}
          <Field
            label="访问范围"
            tip="归档的分组停播：不出现在订阅里，也不能播放。"
          >
            <Select
              ariaLabel="访问范围"
              value={groupForm.form.access}
              options={ACCESS}
              onChange={(next) =>
                setGroupForm({
                  ...groupForm,
                  form: { ...groupForm.form, access: next },
                })
              }
              width={200}
            />
          </Field>
          <hr className="divider" />
          <div className="section-title">质量检测</div>
          <QualityChoice
            value={groupForm.form.qualityMode}
            descriptions={{
              '': '清除本分组设置，跟随源分组、源级与全局。',
              on: '本组频道必检，覆盖源级免检。全局关闭时仍不探测。',
              off: '本组频道免检，不参与质量检测。更具体的频道仍可设为必检。',
            }}
            onChange={(qualityMode) =>
              setGroupForm({ ...groupForm, form: { ...groupForm.form, qualityMode } })
            }
          />
          {!groupForm.isNew ? (
            <p className="hint">三态为本分组设置；实际生效值见下方摘要。</p>
          ) : null}
          {groupEffectiveHint ? <p className="hint">{groupEffectiveHint}</p> : null}

          <hr className="divider" />
          <div className="section-title">失败处理（仅手工频道）</div>
          <div className="row between">
            <span className="muted">手工频道失败后从订阅隐藏</span>
            <Switch
              label="手工频道失败后从订阅隐藏"
              checked={groupForm.form.offlineOnFail}
              onChange={(offlineOnFail) =>
                setGroupForm({
                  ...groupForm,
                  form: { ...groupForm.form, offlineOnFail },
                })
              }
            />
          </div>
          <p className="hint">
            {qualityEnabled === false
              ? '只影响手工频道的订阅输出，不删除频道。全局质量检测已关闭，保存后暂不探测。同步频道由质量准入处理。'
              : qualityEnabled === null
                ? '只影响手工频道的订阅输出，不删除频道。全局质量检测状态未知；同步频道由质量准入处理。'
                : '只影响手工频道的订阅输出，不删除频道。关闭后手工频道失败时仍保留在订阅中，仍按质量设置参与检测。同步频道由质量准入处理。'}
          </p>
          <NetworkBlock
            summary="网络配置 · 分组默认值，频道可以单独覆盖"
            proxy={groupForm.form.proxy}
            onProxy={(proxy) =>
              setGroupForm({ ...groupForm, form: { ...groupForm.form, proxy } })
            }
            headers={groupForm.form.headers}
            onHeaders={(headers) =>
              setGroupForm({ ...groupForm, form: { ...groupForm.form, headers } })
            }
            prefetch={groupForm.prefetch}
            onPrefetch={(prefetch) => setGroupForm({ ...groupForm, prefetch })}
          />
        </Modal>
      )}

      {channelForm && (
        <Modal
          title={channelForm.isNew ? '新建频道' : '编辑频道'}
          onClose={closeChannelForm}
          footer={
            <>
              <button className="ghost" onClick={closeChannelForm}>
                取消
              </button>
              <button onClick={() => void saveChannel()}>保存</button>
            </>
          }
        >
          <div className="fields">
            <Field label="频道 ID" tip="用于订阅地址。建成后不能修改。" hint="建成后不能改。">
              <input
                value={channelForm.form.id}
                disabled={!channelForm.isNew}
                placeholder="如 c1"
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, id: event.target.value },
                  })
                }
              />
            </Field>
            <Field label="频道名称" tip="面板与播放器里显示的频道名称。">
              <input
                value={channelForm.form.name}
                placeholder="如 CCTV-1"
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, name: event.target.value },
                  })
                }
              />
            </Field>
          </div>
          {channelForm.form.sourceId !== '' && (
            <div className="fields">
              <Field
                label="订阅来源"
                tip="开启时，同步用来源覆盖名称、地址和台标。关闭时保留当前值。"
                hint={
                  channelForm.form.syncFollow
                    ? FOLLOW_HINT
                    : `${FIXED_HINT} 勾选后恢复跟随。`
                }
              >
                <div className="row">
                  <Badge tone="info">
                    来源：{sourceNames[channelForm.form.sourceId] ?? channelForm.form.sourceId}
                  </Badge>
                  <label>
                    <input
                      type="checkbox"
                      checked={channelForm.form.syncFollow}
                      onChange={(event) =>
                        setChannelForm({
                          ...channelForm,
                          form: { ...channelForm.form, syncFollow: event.target.checked },
                        })
                      }
                    />{' '}
                    跟随订阅源
                  </label>
                </div>
              </Field>
            </div>
          )}
          <div className="fields">
            <Field label="源地址" tip="频道原始地址。系统从这里读取清单与切片。">
              <input
                value={channelForm.form.url}
                placeholder="http://upstream/index.m3u8"
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, url: event.target.value },
                  })
                }
              />
            </Field>
            <Field label="频道台标地址" tip="播放器列表里显示的台标地址。可以填站内路径或外部图片地址。">
              <input
                value={channelForm.form.logo}
                placeholder="/static/logo/x.png 或 https://…"
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, logo: event.target.value },
                  })
                }
              />
            </Field>
          </div>
          <div className="fields">
            <Field label="EPG 频道 ID" tip="用于匹配节目单的频道标识。留空时使用频道 ID。" hint="留空则同频道 ID。">
              <input
                value={channelForm.form.tvgId}
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, tvgId: event.target.value },
                  })
                }
              />
            </Field>
            <Field
              label="EPG 频道名称"
              tip="用于匹配节目单的频道名称。名称不完全相同时，可填 EPG 里的名称作为别名，例如本地「无线新闻台」填「无线新闻」。"
              hint="留空则同频道名称。"
            >
              <input
                value={channelForm.form.tvgName}
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, tvgName: event.target.value },
                  })
                }
              />
            </Field>
          </div>

          <hr className="divider" />
          <div className="section-title">地址解析</div>
          <Field
            label="地址来源"
            tip="固定地址直接读取。解析脚本先运行脚本，再使用脚本的输出。"
          >
            <Select
              ariaLabel="地址来源"
              value={channelForm.form.upstream}
              options={[
                { value: 'static', label: '固定地址', desc: '直接读取下面的源地址。' },
                { value: 'script', label: '解析脚本', desc: '先运行脚本，再把输出当作源地址。' },
              ]}
              onChange={(next) =>
                setChannelForm({
                  ...channelForm,
                  form: {
                    ...channelForm.form,
                    upstream: next as 'static' | 'script',
                  },
                })
              }
              width={160}
            />
          </Field>
          {channelForm.form.upstream === 'script' && (
            <div className="fields">
              <Field
                label="脚本"
                tip="脚本的输出就是源地址。点「管理」可上传、覆盖或删除脚本。"
                hint="位于 <缓存目录>/resolvers/。"
              >
                <div className="input-group">
                  <Select
                    ariaLabel="脚本"
                    value={channelForm.form.script}
                    options={[
                      { value: '', label: '（请选择）' },
                      ...scripts.map((name) => ({ value: name, label: name })),
                    ]}
                    onChange={(next) =>
                      setChannelForm({
                        ...channelForm,
                        form: { ...channelForm.form, script: next },
                      })
                    }
                  />
                  <button
                    className="ghost"
                    type="button"
                    title="管理解析脚本，查看脚本开发指南"
                    onClick={() => setScriptManagerOpen(true)}
                  >
                    管理
                  </button>
                </div>
              </Field>
              <Field label="脚本参数" tip="传给解析脚本的参数。不需要时留空。">
                <input
                  value={channelForm.form.scriptArg}
                  onChange={(event) =>
                    setChannelForm({
                      ...channelForm,
                      form: { ...channelForm.form, scriptArg: event.target.value },
                    })
                  }
                />
              </Field>
              <Field label="缓存秒数" tip="脚本结果的缓存时间。0 表示每次都重新运行脚本。">
                <NumberBox
                  min={0}
                  value={channelForm.form.scriptTtl}
                  onChange={(next) =>
                    setChannelForm({
                      ...channelForm,
                      form: { ...channelForm.form, scriptTtl: next },
                    })
                  }
                />
              </Field>
            </div>
          )}
          <div className="preview">
            {channelForm.form.upstream === 'script'
              ? `python3 resolvers/${channelForm.form.script || '…'} ${channelForm.form.scriptArg}`.trim()
              : channelForm.form.url || '（尚未填写）'}
            {channelForm.form.upstream === 'static' && channelForm.form.url !== '' && (
              <button
                className="icon-btn"
                title="复制"
                onClick={() => void copy(channelForm.form.url, '源地址')}
              >
                <Icon name="copy" size={13} />
              </button>
            )}
          </div>

          <Field
            label="工作模式"
            tip="频道可以单独覆盖分组的工作模式。未设置时跟随分组。"
            hint={
              channelForm.form.modeFromSource
                ? '当前值来自订阅源默认。手动修改后以频道为准。'
                : undefined
            }
          >
            <Select
              ariaLabel="工作模式"
              value={channelForm.form.mode}
              options={channelModeOptions(
                groups.find((group) => group.id === channelForm.gid)?.mode ?? 'proxy',
              )}
              onChange={(next) =>
                setChannelForm({
                  ...channelForm,
                  form: { ...channelForm.form, mode: next, modeFromSource: false },
                })
              }
              width={220}
            />
          </Field>
          {channelForm.form.upstream === 'script' &&
            (channelForm.form.mode === 'passthrough' ||
              (channelForm.form.mode === '' &&
                (groups.find((group) => group.id === channelForm.gid)?.mode ?? 'proxy') ===
                  'passthrough')) && (
              <p className="msg warn">
                直通模式不运行解析脚本，播放器会直接使用源地址。
              </p>
            )}

          <details className="block">
            <summary>
              <Icon name="livestream" size={13} />
              回看配置
            </summary>
            <div className="row between" style={{ marginBottom: 8 }}>
              <span className="muted">保留历史切片，可以回看过去的节目。</span>
              <Switch
                label="开启回看"
                checked={channelForm.form.livestream}
                onChange={(livestream) =>
                  setChannelForm({ ...channelForm, form: { ...channelForm.form, livestream } })
                }
              />
            </div>
            {channelForm.form.livestream && (
              <div className="fields">
                <Field label="保留小时数" tip="历史切片保留的时长。0 表示不按时间限制。" hint="0 表示不限制。">
                  <NumberBox
                    min={0}
                    value={channelForm.form.timeshiftHours}
                    onChange={(next) =>
                      setChannelForm({
                        ...channelForm,
                        form: { ...channelForm.form, timeshiftHours: next },
                      })
                    }
                  />
                </Field>
                <Field label="磁盘上限（GB）" hint="0 表示不限制。">
                  <NumberBox
                    min={0}
                    value={channelForm.form.timeshiftMaxGb}
                    onChange={(next) =>
                      setChannelForm({
                        ...channelForm,
                        form: { ...channelForm.form, timeshiftMaxGb: next },
                      })
                    }
                  />
                </Field>
              </div>
            )}
          </details>

          <hr className="divider" />
          <div className="section-title">
            质量检测
            {channelDisplay?.badge ? (
              <Badge tone={channelDisplay.tone}>{channelDisplay.badge}</Badge>
            ) : null}
          </div>
          <QualityChoice
            value={channelForm.form.qualityMode}
            descriptions={{
              '': '清除本频道设置，跟随分组、源与全局。',
              on: '本频道必检，覆盖上层免检。',
              off: '本频道免检，不参与质量检测。质量路径不移出、不隐藏。',
            }}
            onChange={(qualityMode) =>
              setChannelForm({
                ...channelForm,
                form: { ...channelForm.form, qualityMode },
              })
            }
          />
          <p className="hint">
            {channelForm.isNew
              ? '新建频道：保存后按本层设置计算。'
              : '三态为本频道设置；实际生效值见标题徽章与下方说明。'}
          </p>
          {channelDisplay ? <p className="hint">{channelDisplay.summary}</p> : null}

          <hr className="divider" />
          <div className="section-title">失败处理</div>
          {channelForm.form.sourceId ? (
            <p className="hint">
              由源门控管理，失败立即移出。源停用或删除时可选择保留频道。
            </p>
          ) : (
            <>
              <Field
                label="失败后从订阅隐藏"
                tip="仅影响订阅清单，不删除频道。失败处理不改变质量检测是否参与。"
                hint={
                  channelDetect === false
                    ? '保存后本频道不参与质量检测。「保留」只不从订阅隐藏。'
                    : qualityEnabled === false
                      ? '全局质量检测已关闭，保存后本频道暂不探测。「保留」只不从订阅隐藏。'
                      : qualityEnabled === null
                        ? '「保留」只不从订阅隐藏；是否探测以实际全局状态为准。'
                        : channelDetect === true
                          ? '「保留」只不从订阅隐藏；本频道仍按质量设置参与检测。'
                          : '「保留」只不从订阅隐藏；是否探测以实际生效状态为准。'
                }
              >
                <Select
                  ariaLabel="失败后从订阅隐藏"
                  value={channelForm.form.offlineOnFail}
                  options={offlineOptions(qualityEnabled, channelDetect)}
                  onChange={(next) =>
                    setChannelForm({
                      ...channelForm,
                      form: {
                        ...channelForm.form,
                        offlineOnFail: next as ChannelForm['offlineOnFail'],
                      },
                    })
                  }
                  width={200}
                />
              </Field>
            </>
          )}

          <NetworkBlock
            summary="网络配置 · 留空则使用分组配置"
            proxy={channelForm.form.proxy}
            onProxy={(proxy) =>
              setChannelForm({ ...channelForm, form: { ...channelForm.form, proxy } })
            }
            headers={channelForm.form.headers}
            onHeaders={(headers) =>
              setChannelForm({ ...channelForm, form: { ...channelForm.form, headers } })
            }
            prefetch={channelForm.prefetch}
            onPrefetch={(prefetch) => setChannelForm({ ...channelForm, prefetch })}
          />
        </Modal>
      )}

      {channelForm && scriptManagerOpen && (
        <ScriptManagerModal
          kind="resolver"
          initialName={channelForm.form.script}
          onClose={() => setScriptManagerOpen(false)}
          onChanged={(saved) => {
            void loadScripts().then((names) => {
              setChannelForm((current) => {
                if (!current) return current;
                // 从脚本管理返回后直接选中刚保存的文件。
                if (saved) {
                  return {
                    ...current,
                    form: { ...current.form, upstream: 'script', script: saved },
                  };
                }
                // 选中的脚本被删除时清空，避免保存失效引用。
                if (current.form.script === '' || names.includes(current.form.script)) {
                  return current;
                }
                return { ...current, form: { ...current.form, script: '' } };
              });
            });
          }}
        />
      )}

      {importing && (
        <Modal
          title={
            importing.kind === 'm3u' ? 'M3U 导入' : importing.force ? 'JSON 覆盖导入' : 'JSON 导入'
          }
          onClose={() => setImporting(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setImporting(null)}>
                取消
              </button>
              <button
                title="按当前文本导入分组"
                disabled={importText.trim() === ''}
                onClick={() => void submitImport()}
              >
                导入
              </button>
            </>
          }
        >
          {importing.kind === 'm3u' ? (
            <Field
              label="同名分组处理"
              tip="选择导入内容遇到同名分组时怎么做。"
            >
              <Select
                ariaLabel="M3U 导入模式"
                value={m3uMode}
                options={[
                  { value: 'append', label: '跳过同名分组', desc: '只导入新分组。' },
                  { value: 'merge', label: '补齐同名分组', desc: '保留原频道，只加入缺少的。' },
                  { value: 'replace', label: '替换同名分组', desc: '整组换成导入的内容。' },
                ]}
                onChange={(next) =>
                  setM3uMode(next as 'append' | 'merge' | 'replace')
                }
                width={260}
              />
            </Field>
          ) : (
            <p className="muted">
              {importing.force
                ? '按分组 ID 覆盖：已有的分组整体替换，其余新增。'
                : '按分组 ID 追加：已有的分组跳过，其余新增。'}
            </p>
          )}
          <Field
            label={importing.kind === 'm3u' ? 'M3U 文本' : '分组 JSON 数组'}
            tip="导入会新增或覆盖分组。重复的频道 ID 按所选方式处理。"
          >
            <textarea
              style={{ minHeight: 300 }}
              placeholder={
                importing.kind === 'm3u'
                  ? '#EXTM3U\n#EXTINF:-1 tvg-id="cctv1" group-title="央视",CCTV-1\nhttp://…'
                  : '[{ "id": "cctv", "name": "央视", "mode": "proxy", "channels": [] }]'
              }
              value={importText}
              onChange={(event) => setImportText(event.target.value)}
            />
          </Field>
        </Modal>
      )}

      {tracks && (
        <Modal
          title={`轨道 ${tracks.gid}/${tracks.cid}`}
          onClose={() => setTracks(null)}
          footer={
            <button className="ghost" onClick={() => setTracks(null)}>
              关闭
            </button>
          }
        >
          <pre className="mono" style={{ whiteSpace: 'pre-wrap' }}>
            {tracks.body}
          </pre>
        </Modal>
      )}

      {batchMode && (
        <Modal
          title="批量修改工作模式"
          onClose={() => {
            if (!batchBusy) setBatchMode(null);
          }}
          footer={
            <>
              <button
                className="ghost"
                disabled={batchBusy}
                onClick={() => setBatchMode(null)}
              >
                取消
              </button>
              <button
                disabled={batchBusy || !batchModeChanged}
                onClick={() => void applyBatchMode()}
              >
                {batchBusy ? '保存中…' : '应用修改'}
              </button>
            </>
          }
        >
          <p className="muted">已选 {selectionText}。修改会立即保存。</p>
          {selected.length > 0 && (
            <Field
              label="分组工作模式"
              tip="所选分组统一改为这个模式。组内频道的单独工作模式不会随之改动。"
            >
              <Select
                ariaLabel="批量修改分组工作模式"
                value={batchMode.group}
                options={batchGroupOptions}
                onChange={(group) =>
                  setBatchMode({ ...batchMode, group })
                }
                disabled={batchBusy}
                width={280}
              />
            </Field>
          )}
          {selectedChannels.length > 0 && (
            <Field
              label="频道工作模式"
              tip="所选频道统一改为这个模式。选择「跟随分组」会清除频道单独设置。"
            >
              <Select
                ariaLabel="批量修改频道工作模式"
                value={batchMode.channel}
                options={batchChannelOptions}
                onChange={(channel) =>
                  setBatchMode({ ...batchMode, channel })
                }
                disabled={batchBusy}
                width={280}
              />
            </Field>
          )}
        </Modal>
      )}

      {confirmBatch ? (
        <Confirm
          title="批量删除选中项？"
          text={`${
            selected.length > 0 && selectedLooseChannels.length > 0
              ? `将删除选中的 ${selected.length} 个分组及其全部频道，以及 ${selectedLooseChannels.length} 个其他频道。这个操作不能撤销。`
              : selected.length > 0
                ? `将删除选中的 ${selected.length} 个分组及其全部频道。这个操作不能撤销。`
                : `将删除选中的 ${selectedLooseChannels.length} 个频道。这个操作不能撤销。`
          }${
            batchRuleRefs > 0
              ? `有 ${batchRuleRefs} 条全局频道匹配规则使用选中的分组作为目标。删除分组后，系统停用这些规则。`
              : ''
          }`}
          confirmText="删除选中项"
          onCancel={() => setConfirmBatch(false)}
          onConfirm={() => {
            setConfirmBatch(false);
            void removeSelected();
          }}
        />
      ) : null}

      {removing && (
        <Confirm
          title={removing.kind === 'group' ? '删除分组' : '删除频道'}
          text={
            removing.kind === 'group'
              ? `确认删除「${removing.label}」？此操作不可撤销。${
                  (removing.refs ?? 0) > 0
                    ? `有 ${removing.refs} 条全局频道匹配规则使用这个分组作为目标。删除分组后，系统停用这些规则。`
                    : ''
                }`
              : removing.synced
                ? `确认删除「${removing.label}」？此操作不可撤销。这个频道来自订阅源，删除后会加入排除列表，下次同步不会恢复。`
                : `确认删除「${removing.label}」？此操作不可撤销。`
          }
          onCancel={() => setRemoving(null)}
          onConfirm={() => void doRemove()}
        />
      )}

      {qualityConfirm ? (
        <Confirm
          title="重新校验这个频道？"
          text={
            qualityConfirm.measureOnly === true
              ? `将测量「${qualityConfirm.label}」。质量检测已关闭，只测量，不改分组与订阅。`
              : qualityConfirm.manual
                ? `将校验「${qualityConfirm.label}」。失败后按失败处理保留或从订阅隐藏，不会移出分组。`
                : qualityConfirm.fixed
                  ? `将校验「${qualityConfirm.label}」。固定来源频道失败后保留在分组，不移出。`
                  : qualityConfirm.measureOnly === false
                    ? `将校验「${qualityConfirm.label}」。失败会由质量准入移出分组。`
                    : `将校验「${qualityConfirm.label}」。失败后是否移出取决于全局质量开关。`
          }
          confirmText="开始校验"
          onCancel={() => setQualityConfirm(null)}
          onConfirm={() => {
            const target = qualityConfirm;
            setQualityConfirm(null);
            void checkQuality(target.gid, target.cid, qualityIgnoreCache);
          }}
        >
          <BypassCacheOption
            checked={qualityIgnoreCache}
            onChange={setQualityIgnoreCache}
          />
        </Confirm>
      ) : null}

      {sortViewGroup && (
        <SortViewDialog
          group={sortViewGroup}
          sourceNames={sourceNames}
          onClose={() => setSortViewGroup(null)}
          onSaved={async (message) => {
            const reloaded = await reloadAll(true);
            setSortViewGroup(null);
            if (reloaded) ok(message);
            else err(`${message}，但列表刷新失败，请手动刷新`);
          }}
          onError={(message) => err(message)}
          onDirtyChange={onDirtyChange}
        />
      )}

      {outputGroup && (
        <SubscriptionOutputDialog
          key={outputGroup.id}
          group={outputGroup}
          sourceNames={sourceNames}
          onClose={() => setOutputGroup(null)}
          onSaved={async (message) => {
            const reloaded = await reloadAll(true);
            if (reloaded) ok(message);
            else err(`${message}，但列表刷新失败，请手动刷新`);
          }}
          onDirtyChange={onDirtyChange}
        />
      )}

      <ChannelPreviewModal
        request={previewRequest}
        onClose={() => setPreviewRequest(null)}
      />

      {node}
    </>
  );
}
